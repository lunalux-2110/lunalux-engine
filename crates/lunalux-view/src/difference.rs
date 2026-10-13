//! MV-12: a difference tile — one picture minus another.
//!
//! The owner's bench notes of 2026-09-26: *"Comparing pyrowave is tough
//! visually. I feel like we should do the old invert and add pixel trick
//! where you take the uncompressed and the compressed streams, invert one
//! of them, add the pixels together to show the difference."*
//!
//! A layout's `diff` line (see [`crate::layout`]) is a tile with two
//! inputs of its own, A and B (MV-32: on a wall, two receivers a
//! controller routes to). This module shows `mid-grey + gain × (A − B)`
//! on each sample, in the tile the line places, with a gain of ×1, ×4 or
//! ×16 ([`GAINS`]) so a 1-code difference can be seen.
//!
//! # Which frames are subtracted
//!
//! The newest frame of each is the wrong pair: LAT-01 measured PyroWave's
//! path at one frame, so the newest raw and the newest decoded frame are
//! different frames, and on a moving picture their difference is the
//! motion, not the codec. So each side keeps its last [`HELD`] frames,
//! copied on the GPU as they are shown, and the pair subtracted is the
//! newest frame the two sides **share**:
//!
//! - **by LAT-01's frame strip** when both carry one: the counter
//!   `pattern latency` writes as 24 cells above the bottom tenth, read on
//!   the GPU and read back. It is the frame's content, so it holds when
//!   the two streams' timestamps do not agree (with `--ptp` the coded
//!   sender counts from 0, LAT-01's notes) and when a loaded sender has
//!   slipped one stream against the other (MV-12's first run); or
//! - **by RTP timestamp** when the two carry the same one: one sender's
//!   twin streams (`lunalux-pattern --codec`) stamp a frame alike; or
//! - **by picture** (MV-32) for two senders fed by one source. Their
//!   timestamps never agree, even on one PTP clock: each sender's grid
//!   starts at its own first frame, so the same picture is stamped a
//!   fraction of a frame apart. Each held frame's thumbnail — the mean
//!   luma of a 32x18 grid, read on the GPU and read back — is compared,
//!   and the pair whose thumbnails agree best is the same frame. On a
//!   moving picture the neighbouring frames differ by the motion, which
//!   a codec's error, averaged over a cell, does not come near.
//!
//! A timestamp match is checked against the pictures when both have
//! thumbnails, and loses to a better picture match: a sender that slipped
//! one stream against the other (MV-12's first run) stamps frames two
//! apart alike.
//!
//! [`pair`] is that choice on plain values.
//!
//! # When it is black
//!
//! One verdict a pass, as MV-23 has it for every tile: the difference is
//! up only while **both** its inputs are live and the two share a frame
//! among those held. Otherwise it is black with NO SIGNAL, and the window
//! says why beneath — which of A and B has no signal, or that the two share no
//! frame, or that they are different sizes. A difference is never a
//! frozen picture: the held frames slide on as frames arrive, so two
//! streams that stop matching stop being subtracted within [`HELD`]
//! frames.
//!
//! # Where the output goes
//!
//! The difference is written as ST 2110-20 pgroups into an ordinary
//! [`Unpacker`]'s source buffer, so the tile is unpacked, letterboxed,
//! blitted, snapshotted and composed into the wall's re-sends by the code
//! every other tile goes through.
//!
//! # PSNR
//!
//! When the wall asks, each subtraction also sums the luma squared error
//! per row on the GPU, read back a pass or two later: [`PsnrMeter`] turns
//! the last second of them into one figure, luma, peak 1023 — the codec
//! acceptance's convention (C-04).

use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::layout::Composition;
use crate::unpack::Unpacker;

/// The shader: the subtraction, and the strip reader.
const DIFFERENCE_WGSL: &str = include_str!("difference.wgsl");

/// The gains the wall's menu offers, in order.
pub const GAINS: [u32; 3] = [1, 4, 16];

/// Frames kept of each side. Enough for a path several frames behind the
/// other — LAT-01 measured one, flickering to two — and small enough that
/// two streams that stop sharing frames go black within 100 ms at 60 fps,
/// MV-23's floor.
pub const HELD: usize = 6;

/// How much of the recent past a PSNR is over: the brief's "the last
/// second".
pub const PSNR_WINDOW: Duration = Duration::from_secs(1);

/// How often a live difference tile writes its PSNR in the run's log
/// (MV-32), so a run's figure can be read after it as well as seen.
pub const REPORT_EVERY: Duration = Duration::from_secs(10);

/// The largest 10-bit code: a PSNR's peak, as the codec acceptance takes it.
const PEAK: f64 = 1023.0;

/// Pixel groups per `sse` entry; must match `SSE_CHUNK` in the shader.
const SSE_CHUNK: u32 = 1024;

/// Must match `@workgroup_size(64)` on `difference`.
const WORKGROUP: u32 = 64;

/// A thumbnail's cells: must match `THUMB_COLUMNS * THUMB_ROWS` in the
/// shader.
const THUMB_CELLS: usize = 32 * 18;

/// How much worse than the best a pair of thumbnails may be and still
/// count as as good — summed over the cells, so one code of 1023 a cell
/// on average. Below anything a frame of motion moves, and above the
/// rounding of two codings of one picture.
const THUMB_SLACK: u64 = THUMB_CELLS as u64;

/// How a pair of frames was found to be the same frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchedBy {
    /// Both carry the same RTP timestamp.
    Timestamp,
    /// Both carry the same LAT-01 frame strip.
    Strip,
    /// Their thumbnails agree best (MV-32).
    Picture,
}

/// What a difference tile shows, as the render thread judged it this pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DifferenceState {
    /// The difference is up.
    Live(MatchedBy),
    /// Input A, input B, or both have no picture (`true` for each that
    /// has none).
    Missing { a: bool, b: bool },
    /// Both have pictures, and none of the frames held of one is a frame
    /// of the other.
    Unmatched,
    /// The two are different rasters, which cannot be subtracted.
    Sizes { a: (u32, u32), b: (u32, u32) },
}

/// A difference tile, as the window and the wall's words are told of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DifferenceDisplay {
    /// The layout tile it draws in.
    pub tile: usize,
    pub state: DifferenceState,
    /// Luma PSNR over the last [`PSNR_WINDOW`] of subtracted frames, in
    /// dB; infinite when every one was identical. `None` while PSNR is off
    /// or nothing has been measured.
    pub psnr: Option<f64>,
}

/// A difference tile's verdict in words, for the run's log.
pub(crate) fn describe(shown: &DifferenceDisplay) -> String {
    match shown.state {
        DifferenceState::Live(by) => format!(
            "live, matched by {}, {}",
            match by {
                MatchedBy::Timestamp => "RTP timestamp",
                MatchedBy::Strip => "frame strip",
                MatchedBy::Picture => "picture",
            },
            match shown.psnr {
                Some(psnr) if psnr.is_infinite() => "PSNR Y ∞ (identical)".to_string(),
                Some(psnr) => format!("PSNR Y {psnr:.1} dB"),
                None => "no PSNR yet".to_string(),
            }
        ),
        DifferenceState::Missing { a, b } => format!(
            "NO SIGNAL — {} no signal",
            match (a, b) {
                (true, true) => "A and B have",
                (true, false) => "A has",
                _ => "B has",
            }
        ),
        DifferenceState::Unmatched => {
            format!("NO SIGNAL — A and B share no frame in the last {HELD}")
        }
        DifferenceState::Sizes { a, b } => {
            format!("NO SIGNAL — A is {}x{}, B is {}x{}", a.0, a.1, b.0, b.1)
        }
    }
}

/// What a held frame is known by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameKey {
    /// Order of arrival on its side: larger is newer.
    pub seq: u64,
    pub rtp: u32,
    /// LAT-01's counter, once it has been read back; `None` before, and
    /// for a frame with no strip.
    pub strip: Option<u32>,
    /// Its thumbnail (MV-32), once it has been read back.
    pub thumb: Option<Arc<[u32]>>,
}

/// How far apart two thumbnails are: the sum over their cells of the
/// difference in mean luma.
fn distance(a: &[u32], b: &[u32]) -> u64 {
    a.iter()
        .zip(b)
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum()
}

/// The newest pair of frames, one held of each side, that are the same
/// frame: by strip when both sides carry one, else by RTP timestamp, else
/// by picture.
///
/// **The strip wins when there is one**, because it is the frame's own
/// content and a timestamp is only where the sender put it. MV-12's first
/// run found why: under load, `pattern latency --codec` missed a few slots
/// on one stream and not the other, and from then on equal timestamps were
/// frames two apart. While either side has no strip read yet, nothing is
/// paired by strip, and a side whose frames carry none is paired by RTP.
///
/// **A timestamp is checked by the pictures** (MV-32) when the frames
/// have thumbnails: an RTP match whose thumbnails are further apart than
/// the best pair's, by more than [`THUMB_SLACK`], loses to that pair. With
/// no RTP match at all, the best pair by picture is the match — two
/// senders fed by one source.
///
/// "Newest" is the pair whose two arrivals are latest together, so a pair
/// found by one side's newest frame and the other's oldest loses to one
/// that is recent on both.
pub(crate) fn pair(a: &[FrameKey], b: &[FrameKey]) -> Option<(usize, usize, MatchedBy)> {
    let newest = |same: &dyn Fn(&FrameKey, &FrameKey) -> bool| {
        let mut best: Option<(usize, usize, u64)> = None;
        for (i, x) in a.iter().enumerate() {
            for (j, y) in b.iter().enumerate() {
                let order = x.seq + y.seq;
                if same(x, y) && best.is_none_or(|(_, _, at)| order > at) {
                    best = Some((i, j, order));
                }
            }
        }
        best.map(|(i, j, _)| (i, j))
    };
    let striped = |side: &[FrameKey]| side.iter().any(|key| key.strip.is_some());
    if striped(a) && striped(b) {
        return newest(&|x, y| x.strip.is_some() && x.strip == y.strip)
            .map(|(i, j)| (i, j, MatchedBy::Strip));
    }
    let apart =
        |x: &FrameKey, y: &FrameKey| Some(distance(x.thumb.as_deref()?, y.thumb.as_deref()?));
    let closest = a
        .iter()
        .flat_map(|x| b.iter().filter_map(move |y| apart(x, y)))
        .min();
    let near = |x: &FrameKey, y: &FrameKey| {
        closest.is_some_and(|best| apart(x, y).is_some_and(|d| d <= best + THUMB_SLACK))
    };
    let by_rtp = newest(&|x, y| {
        x.rtp == y.rtp && (closest.is_none() || apart(x, y).is_none() || near(x, y))
    });
    if let Some((i, j)) = by_rtp {
        return Some((i, j, MatchedBy::Timestamp));
    }
    newest(&near).map(|(i, j)| (i, j, MatchedBy::Picture))
}

/// Luma PSNR of `sse` over `samples`, peak 1023: `None` for no samples,
/// infinite for no error.
pub(crate) fn psnr_of(sse: u64, samples: u64) -> Option<f64> {
    if samples == 0 {
        return None;
    }
    if sse == 0 {
        return Some(f64::INFINITY);
    }
    let mse = sse as f64 / samples as f64;
    Some(10.0 * (PEAK * PEAK / mse).log10())
}

/// The last [`PSNR_WINDOW`] of measured frames, summed.
#[derive(Debug, Default)]
pub(crate) struct PsnrMeter {
    frames: VecDeque<(Instant, u64, u64)>,
}

impl PsnrMeter {
    pub(crate) fn record(&mut self, at: Instant, sse: u64, samples: u64) {
        self.frames.push_back((at, sse, samples));
        self.forget_before(at);
    }

    /// Over the frames measured in the window ending `now`.
    pub(crate) fn psnr(&mut self, now: Instant) -> Option<f64> {
        self.forget_before(now);
        let (sse, samples) = self
            .frames
            .iter()
            .fold((0u64, 0u64), |(e, n), &(_, sse, samples)| {
                (e.saturating_add(sse), n + samples)
            });
        psnr_of(sse, samples)
    }

    pub(crate) fn clear(&mut self) {
        self.frames.clear();
    }

    fn forget_before(&mut self, now: Instant) {
        while self
            .frames
            .front()
            .is_some_and(|&(at, _, _)| now.saturating_duration_since(at) > PSNR_WINDOW)
        {
            self.frames.pop_front();
        }
    }
}

/// A small copy of GPU memory on its way back, in a staging buffer of its
/// own.
struct Readback {
    buffer: wgpu::Buffer,
    /// 0 while mapping, 1 mapped, 2 failed.
    state: Arc<AtomicU8>,
    mapping: bool,
}

impl Readback {
    /// Record a copy of `size` bytes of `source` at `offset` into a new
    /// staging buffer. [`Self::map`] once the encoder has been submitted.
    fn record(
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Buffer,
        offset: u64,
        size: u64,
    ) -> Self {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("difference readback"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_buffer_to_buffer(source, offset, &buffer, 0, size);
        Self {
            buffer,
            state: Arc::new(AtomicU8::new(0)),
            mapping: false,
        }
    }

    /// Ask for the copy back. After the submit that holds it: a buffer
    /// waiting to be mapped cannot be used by a submission.
    fn map(&mut self) {
        let state = Arc::clone(&self.state);
        self.buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                state.store(if result.is_ok() { 1 } else { 2 }, Ordering::Release);
            });
        self.mapping = true;
    }

    /// The bytes, once they are back: `Some(None)` for a copy that failed.
    fn take(&self) -> Option<Option<Vec<u8>>> {
        if !self.mapping {
            return None;
        }
        match self.state.load(Ordering::Acquire) {
            1 => {
                let bytes = self
                    .buffer
                    .slice(..)
                    .get_mapped_range()
                    .ok()
                    .map(|range| range.to_vec());
                self.buffer.unmap();
                Some(bytes)
            }
            2 => Some(None),
            _ => None,
        }
    }
}

/// The two pipelines, built once per window.
pub(crate) struct DifferencePass {
    difference: wgpu::ComputePipeline,
    difference_layout: wgpu::BindGroupLayout,
    strip: wgpu::ComputePipeline,
    strip_layout: wgpu::BindGroupLayout,
    /// MV-32: a held frame's thumbnail, on the strip's bindings.
    thumbnail: wgpu::ComputePipeline,
}

fn storage(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn uniform(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

impl DifferencePass {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("difference"),
            source: wgpu::ShaderSource::Wgsl(DIFFERENCE_WGSL.into()),
        });
        let pipeline = |entry: &str, layout: &wgpu::BindGroupLayout| {
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(entry),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };
        let difference_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("difference bindings"),
            entries: &[
                uniform(0),
                storage(1, true),
                storage(2, true),
                storage(3, false),
                storage(4, false),
            ],
        });
        let strip_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("strip bindings"),
            entries: &[
                uniform(5),
                storage(6, true),
                storage(7, false),
                storage(8, false),
            ],
        });
        Self {
            difference: pipeline("difference", &difference_layout),
            strip: pipeline("strip", &strip_layout),
            thumbnail: pipeline("thumbnail", &strip_layout),
            difference_layout,
            strip_layout,
        }
    }
}

/// One frame held of one side.
struct Held {
    buffer: wgpu::Buffer,
    key: Option<FrameKey>,
    /// The strip reader's bindings for this frame's buffer, and the
    /// thumbnail's.
    strip_bind: wgpu::BindGroup,
    strip: Option<Readback>,
    thumb: Option<Readback>,
}

/// One side of a difference: its last [`HELD`] frames.
struct Side {
    /// `(width, height)` the frames held are, when any are.
    geometry: Option<(u32, u32)>,
    held: Vec<Held>,
    /// Where the next frame goes.
    next: usize,
    seq: u64,
    /// The strip reader's output, one aligned slot per held frame.
    strip_out: Option<wgpu::Buffer>,
    strip_stride: u64,
    /// The thumbnails, one aligned slot per held frame (MV-32).
    thumb_out: Option<wgpu::Buffer>,
    thumb_stride: u64,
}

impl Side {
    fn new() -> Self {
        Self {
            geometry: None,
            held: Vec::new(),
            next: 0,
            seq: 0,
            strip_out: None,
            strip_stride: 0,
            thumb_out: None,
            thumb_stride: 0,
        }
    }

    /// Forget every frame held: its stream has been replaced.
    fn reset(&mut self) {
        for held in &mut self.held {
            held.key = None;
            held.strip = None;
            held.thumb = None;
        }
    }

    fn keys(&self) -> Vec<(usize, FrameKey)> {
        self.held
            .iter()
            .enumerate()
            .filter_map(|(i, held)| Some((i, held.key.clone()?)))
            .collect()
    }

    /// Make room for frames of `width` x `height`, `bytes` long.
    fn allocate(
        &mut self,
        device: &wgpu::Device,
        pass: &DifferencePass,
        width: u32,
        height: u32,
        bytes: u64,
    ) {
        if self.geometry == Some((width, height)) {
            return;
        }
        let align = u64::from(device.limits().min_storage_buffer_offset_alignment).max(4);
        let strip_out = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("difference strip counters"),
            size: align * HELD as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let thumb_stride = (THUMB_CELLS as u64 * 4).next_multiple_of(align);
        let thumb_out = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("difference thumbnails"),
            size: thumb_stride * HELD as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("difference strip geometry"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: true,
        });
        let mut geometry = [0u8; 16];
        for (i, value) in [width, height, width / 2, 0].iter().enumerate() {
            geometry[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        params
            .slice(..)
            .get_mapped_range_mut()
            .expect("created mapped")
            .copy_from_slice(&geometry);
        params.unmap();
        self.held = (0..HELD)
            .map(|slot| {
                let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("difference held frame"),
                    size: bytes.next_multiple_of(4),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let strip_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("strip bindings"),
                    layout: &pass.strip_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: params.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 7,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &strip_out,
                                offset: align * slot as u64,
                                size: NonZeroU64::new(4),
                            }),
                        },
                        wgpu::BindGroupEntry {
                            binding: 8,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &thumb_out,
                                offset: thumb_stride * slot as u64,
                                size: NonZeroU64::new(THUMB_CELLS as u64 * 4),
                            }),
                        },
                    ],
                });
                Held {
                    buffer,
                    key: None,
                    strip_bind,
                    strip: None,
                    thumb: None,
                }
            })
            .collect();
        self.strip_out = Some(strip_out);
        self.strip_stride = align;
        self.thumb_out = Some(thumb_out);
        self.thumb_stride = thumb_stride;
        self.geometry = Some((width, height));
        self.next = 0;
    }

    /// Keep a copy of the frame `source` holds, and start reading its strip.
    #[allow(clippy::too_many_arguments)]
    fn hold(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &DifferencePass,
        source: &wgpu::Buffer,
        width: u32,
        height: u32,
        bytes: u64,
        rtp: u32,
    ) {
        self.allocate(device, pass, width, height, bytes);
        let slot = self.next;
        self.next = (self.next + 1) % HELD;
        self.seq += 1;
        let (Some(strip_out), Some(thumb_out)) = (self.strip_out.as_ref(), self.thumb_out.as_ref())
        else {
            return;
        };
        let held = &mut self.held[slot];
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("difference hold"),
        });
        encoder.copy_buffer_to_buffer(source, 0, &held.buffer, 0, bytes.next_multiple_of(4));
        {
            let mut compute = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("strip"),
                timestamp_writes: None,
            });
            compute.set_pipeline(&pass.strip);
            compute.set_bind_group(0, &held.strip_bind, &[]);
            compute.dispatch_workgroups(1, 1, 1);
            compute.set_pipeline(&pass.thumbnail);
            compute.dispatch_workgroups((THUMB_CELLS as u32).div_ceil(WORKGROUP), 1, 1);
        }
        let mut strip = Readback::record(
            device,
            &mut encoder,
            strip_out,
            self.strip_stride * slot as u64,
            4,
        );
        let mut thumb = Readback::record(
            device,
            &mut encoder,
            thumb_out,
            self.thumb_stride * slot as u64,
            THUMB_CELLS as u64 * 4,
        );
        queue.submit([encoder.finish()]);
        strip.map();
        thumb.map();
        held.key = Some(FrameKey {
            seq: self.seq,
            rtp,
            strip: None,
            thumb: None,
        });
        held.strip = Some(strip);
        held.thumb = Some(thumb);
    }

    /// Take in every strip that has come back.
    fn collect_strips(&mut self) {
        for held in &mut self.held {
            let Some(back) = held.strip.as_ref().and_then(Readback::take) else {
                continue;
            };
            held.strip = None;
            let value = back
                .and_then(|bytes| Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?)))
                .filter(|value| value & 0x8000_0000 != 0)
                .map(|value| value & 0x00FF_FFFF);
            if let Some(key) = held.key.as_mut() {
                key.strip = value;
            }
        }
        // MV-32: and every thumbnail.
        for held in &mut self.held {
            let Some(back) = held.thumb.as_ref().and_then(Readback::take) else {
                continue;
            };
            held.thumb = None;
            let cells: Option<Arc<[u32]>> = back.map(|bytes| {
                bytes
                    .chunks_exact(4)
                    .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
                    .collect()
            });
            if let Some(key) = held.key.as_mut() {
                key.thumb = cells.filter(|cells| cells.len() == THUMB_CELLS);
            }
        }
    }
}

/// One difference tile of the window.
pub(crate) struct DifferenceTile {
    /// The layout tile it draws in, and the places of the two inputs it
    /// subtracts, `a − b` ([`crate::layout::Layout::place`]).
    pub(crate) tile: usize,
    a: usize,
    b: usize,
    sides: [Side; 2],
    /// Where the difference is written and unpacked; `None` until the
    /// first one.
    pub(crate) unpacker: Option<Unpacker>,
    pub(crate) bind_group: Option<wgpu::BindGroup>,
    /// Set when the unpacker was (re)made, for the render thread to
    /// rebuild what binds it; it clears this.
    pub(crate) resized: bool,
    /// Whether its picture is up this pass.
    pub(crate) live: bool,
    /// The pair and gain last subtracted, by seq.
    shown: Option<(u64, u64, u32)>,
    params: Option<wgpu::Buffer>,
    sse: Option<wgpu::Buffer>,
    /// The squared error on its way back, and how many luma samples it is
    /// over.
    sse_back: Option<(Readback, u64)>,
    psnr: PsnrMeter,
    state: DifferenceState,
    /// What the log was last told, and when (MV-32).
    reported: Option<(DifferenceState, Instant)>,
}

impl DifferenceTile {
    /// Every difference tile `composition`'s layout names.
    pub(crate) fn all_of(composition: &Composition) -> Vec<Self> {
        let layout = composition.layout();
        layout
            .tiles()
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.is_difference())
            .filter_map(|(tile, _)| {
                Some(Self::new(
                    tile,
                    layout.side_place(tile, crate::layout::Side::A)?,
                    layout.side_place(tile, crate::layout::Side::B)?,
                ))
            })
            .collect()
    }

    fn new(tile: usize, a: usize, b: usize) -> Self {
        Self {
            tile,
            a,
            b,
            sides: [Side::new(), Side::new()],
            unpacker: None,
            bind_group: None,
            resized: false,
            live: false,
            shown: None,
            params: None,
            sse: None,
            sse_back: None,
            psnr: PsnrMeter::default(),
            state: DifferenceState::Missing { a: true, b: true },
            reported: None,
        }
    }

    /// A line for the run's log (MV-32): when the verdict changes, and
    /// every [`REPORT_EVERY`] while the difference is up — never more
    /// often, so the render thread says little.
    pub(crate) fn report(&mut self, shown: &DifferenceDisplay, now: Instant) -> Option<String> {
        let due = match self.reported {
            None => true,
            Some((state, _)) if state != shown.state => true,
            Some((DifferenceState::Live(_), at)) => {
                now.saturating_duration_since(at) >= REPORT_EVERY
            }
            Some(_) => false,
        };
        if !due {
            return None;
        }
        self.reported = Some((shown.state, now));
        Some(describe(shown))
    }

    /// The places it subtracts, `(a, b)`.
    pub(crate) fn sources(&self) -> (usize, usize) {
        (self.a, self.b)
    }

    /// Whether this tile reads the stream in place `place`.
    pub(crate) fn reads(&self, place: usize) -> bool {
        self.a == place || self.b == place
    }

    /// Forget the frames held of place `place`: a patch put a different
    /// stream there.
    pub(crate) fn forget(&mut self, place: usize) {
        if self.a == place {
            self.sides[0].reset();
        }
        if self.b == place {
            self.sides[1].reset();
        }
        self.shown = None;
        self.psnr.clear();
    }

    /// The stream in place `tile` has just shown a frame, whose pgroups
    /// are in `unpacker`'s source buffer: hold a copy, if this tile reads
    /// it.
    pub(crate) fn hold(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &DifferencePass,
        tile: usize,
        unpacker: &Unpacker,
        rtp: u32,
    ) {
        for (side, of) in [(0, self.a), (1, self.b)] {
            if of == tile {
                self.sides[side].hold(
                    device,
                    queue,
                    pass,
                    unpacker.source_buffer(),
                    unpacker.width(),
                    unpacker.height(),
                    unpacker.frame_bytes() as u64,
                    rtp,
                );
            }
        }
    }

    /// This pass's verdict, and the subtraction if it is a new pair.
    ///
    /// `a_live` and `b_live` are the two inputs' own verdicts this pass
    /// (MV-23). `gain` is the wall's; `psnr` whether the wall wants one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &DifferencePass,
        a_live: bool,
        b_live: bool,
        gain: u32,
        psnr: bool,
        now: Instant,
    ) -> DifferenceDisplay {
        for side in &mut self.sides {
            side.collect_strips();
        }
        self.collect_sse(now);

        self.state = self.judge(a_live, b_live);
        self.live = false;
        if let DifferenceState::Live(_) = self.state {
            self.live = self.subtract(device, queue, pass, gain, psnr);
            if !self.live {
                self.state = DifferenceState::Unmatched;
            }
        }
        if !psnr {
            self.psnr.clear();
        }
        DifferenceDisplay {
            tile: self.tile,
            state: self.state,
            psnr: if psnr { self.psnr.psnr(now) } else { None },
        }
    }

    fn judge(&self, a_live: bool, b_live: bool) -> DifferenceState {
        if !a_live || !b_live {
            return DifferenceState::Missing {
                a: !a_live,
                b: !b_live,
            };
        }
        match (self.sides[0].geometry, self.sides[1].geometry) {
            (Some(a), Some(b)) if a != b => return DifferenceState::Sizes { a, b },
            (Some(_), Some(_)) => {}
            _ => return DifferenceState::Unmatched,
        }
        let keys = |side: &Side| {
            side.keys()
                .into_iter()
                .map(|(_, key)| key)
                .collect::<Vec<_>>()
        };
        match pair(&keys(&self.sides[0]), &keys(&self.sides[1])) {
            Some((_, _, by)) => DifferenceState::Live(by),
            None => DifferenceState::Unmatched,
        }
    }

    /// Subtract the newest shared pair into the tile, unless it is the
    /// pair already there. `false` when there is none.
    fn subtract(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &DifferencePass,
        gain: u32,
        psnr: bool,
    ) -> bool {
        let (held_a, held_b) = (self.sides[0].keys(), self.sides[1].keys());
        let keys = |held: &[(usize, FrameKey)]| {
            held.iter().map(|(_, key)| key.clone()).collect::<Vec<_>>()
        };
        let Some((i, j, _)) = pair(&keys(&held_a), &keys(&held_b)) else {
            return false;
        };
        let ((slot_a, key_a), (slot_b, key_b)) = (held_a[i].clone(), held_b[j].clone());
        let Some((width, height)) = self.sides[0].geometry else {
            return false;
        };
        if self.shown == Some((key_a.seq, key_b.seq, gain)) {
            return self.unpacker.is_some();
        }

        // The tile's own unpacker, at the pair's raster.
        let reallocated = match self.unpacker.as_mut() {
            Some(unpacker) if (unpacker.width(), unpacker.height()) == (width, height) => false,
            Some(unpacker) => {
                if unpacker.resize(device, width, height).is_err() {
                    return false;
                }
                true
            }
            None => match Unpacker::new(device, width, height) {
                Ok(unpacker) => {
                    self.unpacker = Some(unpacker);
                    true
                }
                Err(e) => {
                    lunalux_log::say!(
                        "lunalux-view: a difference tile cannot be {width}x{height}: {e}"
                    );
                    return false;
                }
            },
        };
        let unpacker = self.unpacker.as_ref().expect("just made");
        let pgroups_per_row = unpacker.pgroups_per_row();
        let chunks = pgroups_per_row.div_ceil(SSE_CHUNK).max(1);
        if reallocated || self.params.is_none() {
            self.params = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("difference params"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.sse = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("difference squared error"),
                size: u64::from(height * chunks) * 4,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if reallocated {
            // The window's blit, and any re-send's compose, name the
            // texture and buffer a new unpacker replaced.
            self.bind_group = None;
            self.resized = true;
        }
        let (Some(params), Some(sse)) = (self.params.as_ref(), self.sse.as_ref()) else {
            return false;
        };
        let pgroups = pgroups_per_row * height;
        let mut words = [0u8; 16];
        for (k, value) in [pgroups, pgroups_per_row, gain, chunks].iter().enumerate() {
            words[k * 4..k * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        queue.write_buffer(params, 0, &words);

        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("difference bindings"),
            layout: &pass.difference_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: params.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.sides[0].held[slot_a].buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.sides[1].held[slot_b].buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: unpacker.source_buffer().as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: sse.as_entire_binding(),
                },
            ],
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("difference"),
        });
        encoder.clear_buffer(sse, 0, None);
        {
            let mut compute = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("difference"),
                timestamp_writes: None,
            });
            compute.set_pipeline(&pass.difference);
            compute.set_bind_group(0, &bind, &[]);
            compute.dispatch_workgroups(pgroups.div_ceil(4).div_ceil(WORKGROUP), 1, 1);
        }
        unpacker.dispatch(&mut encoder);
        // One squared error in flight at a time: a frame whose error is
        // not read is simply not in the figure.
        let measure = psnr && self.sse_back.is_none();
        let mut back = measure.then(|| Readback::record(device, &mut encoder, sse, 0, sse.size()));
        queue.submit([encoder.finish()]);
        if let Some(back) = back.as_mut() {
            back.map();
        }
        if let Some(back) = back {
            self.sse_back = Some((back, u64::from(width) * u64::from(height)));
        }
        self.shown = Some((key_a.seq, key_b.seq, gain));
        true
    }

    /// Take in a squared error that has come back.
    fn collect_sse(&mut self, now: Instant) {
        let Some(back) = self.sse_back.as_ref().and_then(|(back, _)| back.take()) else {
            return;
        };
        let samples = self.sse_back.take().map_or(0, |(_, samples)| samples);
        if let Some(bytes) = back {
            let sse = bytes
                .chunks_exact(4)
                .map(|word| u64::from(u32::from_le_bytes([word[0], word[1], word[2], word[3]])))
                .sum();
            self.psnr.record(now, sse, samples);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seq: u64, rtp: u32, strip: Option<u32>) -> FrameKey {
        FrameKey {
            seq,
            rtp,
            strip,
            thumb: None,
        }
    }

    fn thumbed(seq: u64, rtp: u32, level: u32) -> FrameKey {
        FrameKey {
            thumb: Some(vec![level; THUMB_CELLS].into()),
            ..key(seq, rtp, None)
        }
    }

    /// MV-32: no timestamp in common, so the pictures say: the pair is
    /// the one whose thumbnails agree, wherever it is in the two.
    #[test]
    fn with_no_shared_timestamp_the_picture_matches() {
        let a = [
            thumbed(1, 100, 300),
            thumbed(2, 200, 400),
            thumbed(3, 300, 500),
        ];
        let b = [thumbed(1, 7, 200), thumbed(2, 8, 300), thumbed(3, 9, 400)];
        assert_eq!(pair(&a, &b), Some((1, 2, MatchedBy::Picture)));
        // A still picture: every pair alike, and the newest wins.
        let still = |seq: u64, clock: u32| thumbed(seq, seq as u32 * 1500 + clock, 300);
        assert_eq!(
            pair(&[still(1, 0), still(2, 0)], &[still(1, 7), still(2, 7)]),
            Some((1, 1, MatchedBy::Picture))
        );
        // Thumbnails not back yet: nothing to go on.
        assert_eq!(pair(&[key(1, 1, None)], &[key(1, 2, None)]), None);
    }

    /// MV-32: a timestamp match is believed when the pictures agree with
    /// it, and not when another pair's agree better — a slipped sender.
    #[test]
    fn a_timestamp_match_is_checked_by_the_picture() {
        // Same timestamp, same picture (a code apart on average): RTP.
        let a = [thumbed(1, 100, 300), thumbed(2, 200, 400)];
        let b = [thumbed(1, 200, 401), thumbed(2, 300, 500)];
        assert_eq!(pair(&a, &b), Some((1, 0, MatchedBy::Timestamp)));
        // Same timestamp, a different picture; another pair agrees.
        let b = [thumbed(1, 100, 400), thumbed(2, 200, 500)];
        assert_eq!(pair(&a, &b), Some((1, 0, MatchedBy::Picture)));
    }

    /// LAT-01's case: the coded side is a frame behind, so the newest of
    /// each is a different frame, and the pair is the newest they share.
    #[test]
    fn the_pair_is_the_newest_frame_both_sides_hold() {
        let raw = [
            key(10, 3000, None),
            key(11, 6000, None),
            key(12, 9000, None),
        ];
        let coded = [key(20, 0, None), key(21, 3000, None), key(22, 6000, None)];
        assert_eq!(pair(&raw, &coded), Some((1, 2, MatchedBy::Timestamp)));
    }

    #[test]
    fn with_no_shared_timestamp_the_strip_matches() {
        // `--ptp`: the raw sender's RTP is PTP-anchored, the coded one's
        // counts from 0, so no timestamp is shared; the counters are.
        let raw = [key(1, 1_000_000, Some(40)), key(2, 1_003_000, Some(41))];
        let coded = [
            key(1, 0, Some(39)),
            key(2, 3000, Some(40)),
            key(3, 6000, None),
        ];
        assert_eq!(pair(&raw, &coded), Some((0, 1, MatchedBy::Strip)));
    }

    #[test]
    fn frames_that_share_nothing_are_no_pair() {
        let a = [key(1, 100, None), key(2, 200, Some(7))];
        let b = [key(1, 300, None), key(2, 400, Some(8))];
        assert_eq!(pair(&a, &b), None);
        assert_eq!(pair(&a, &[]), None);
        // Two unread strips are not the same strip.
        let c = [key(1, 500, None)];
        let d = [key(1, 600, None)];
        assert_eq!(pair(&c, &d), None);
    }

    /// MV-12's first run: a loaded sender slipped the coded stream two
    /// slots, so equal timestamps are different frames. The strip says so.
    #[test]
    fn a_strip_match_wins_over_a_timestamp_match() {
        let raw = [key(1, 3000, Some(100)), key(2, 4500, Some(101))];
        let coded = [key(1, 3000, Some(98)), key(2, 4500, Some(100))];
        assert_eq!(pair(&raw, &coded), Some((0, 1, MatchedBy::Strip)));
        // And while one side's strips are unread, none is paired by strip.
        let unread = [key(1, 3000, None), key(2, 4500, None)];
        assert_eq!(pair(&raw, &unread), Some((1, 1, MatchedBy::Timestamp)));
    }

    use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};

    /// A frame's wire bytes from a function of each pixel group's place.
    fn frame(width: u32, height: u32, at: impl Fn(u32, u32) -> PixelGroup) -> Vec<u8> {
        let groups: Vec<PixelGroup> = (0..height)
            .flat_map(|row| (0..width / 2).map(move |p| (p, row)))
            .map(|(p, row)| at(p, row))
            .collect();
        let mut bytes = vec![0u8; groups.len() * PGROUP_BYTES];
        pgroup::pack(&groups, &mut bytes).expect("10-bit values");
        bytes
    }

    fn read_back(gpu: &crate::gpu::GpuContext, source: &wgpu::Buffer, bytes: usize) -> Vec<u8> {
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        let mut back = Readback::record(&gpu.device, &mut encoder, source, 0, source.size());
        gpu.queue.submit([encoder.finish()]);
        back.map();
        crate::gpu::wait_for_gpu(&gpu.device);
        let mut out = back.take().flatten().expect("read back");
        out.truncate(bytes);
        out
    }

    fn uploaded(gpu: &crate::gpu::GpuContext, width: u32, height: u32, bytes: &[u8]) -> Unpacker {
        let mut unpacker = Unpacker::new(&gpu.device, width, height).expect("a raster");
        unpacker.upload(&gpu.queue, bytes).expect("a whole frame");
        unpacker
    }

    /// Pass after pass until the readbacks are in, as the render thread's
    /// passes would.
    fn settle(
        gpu: &crate::gpu::GpuContext,
        pass: &DifferencePass,
        tile: &mut DifferenceTile,
        gain: u32,
    ) -> DifferenceDisplay {
        let mut shown = tile.update(
            &gpu.device,
            &gpu.queue,
            pass,
            true,
            true,
            gain,
            true,
            Instant::now(),
        );
        for _ in 0..3 {
            crate::gpu::wait_for_gpu(&gpu.device);
            shown = tile.update(
                &gpu.device,
                &gpu.queue,
                pass,
                true,
                true,
                gain,
                true,
                Instant::now(),
            );
        }
        shown
    }

    /// The subtraction on the GPU, against the arithmetic: mid-grey plus
    /// the gain times the difference, clamped to the legal range, every
    /// component — and the PSNR of what was subtracted.
    #[test]
    fn the_gpu_subtracts_every_sample_and_measures_the_error() {
        let Ok(gpu) = crate::gpu::GpuContext::headless() else {
            eprintln!("SKIPPED: no GPU adapter");
            return;
        };
        // Odd pixel-group counts, so the last invocation's block of four is
        // partial and a row does not start on a word.
        let (width, height) = (70, 3);
        let base = |p: u32, row: u32| PixelGroup {
            cb: 400 + (p % 7) as u16,
            y0: 300 + (p + row) as u16,
            cr: 600 - (p % 5) as u16,
            y1: 700 + row as u16,
        };
        // b: luma one code under a everywhere, a chroma 3 codes over, and
        // one sample far enough out to clamp at ×4.
        let other = |p: u32, row: u32| {
            let g = base(p, row);
            let far = p == 0 && row == 0;
            PixelGroup {
                cb: g.cb - 3,
                y0: if far { g.y0 - 200 } else { g.y0 + 1 },
                cr: g.cr,
                y1: g.y1 + 1,
            }
        };
        let (a_bytes, b_bytes) = (frame(width, height, base), frame(width, height, other));
        let a = uploaded(&gpu, width, height, &a_bytes);
        let b = uploaded(&gpu, width, height, &b_bytes);

        let pass = DifferencePass::new(&gpu.device);
        let mut tile = DifferenceTile::new(2, 0, 1);
        tile.hold(&gpu.device, &gpu.queue, &pass, 0, &a, 9000);
        tile.hold(&gpu.device, &gpu.queue, &pass, 1, &b, 9000);
        let shown = settle(&gpu, &pass, &mut tile, 4);
        assert_eq!(shown.state, DifferenceState::Live(MatchedBy::Timestamp));
        assert!(tile.live);

        let unpacker = tile.unpacker.as_ref().expect("a picture");
        let out = read_back(&gpu, unpacker.source_buffer(), a_bytes.len());
        for (i, bytes) in out.chunks_exact(PGROUP_BYTES).enumerate() {
            let got = pgroup::unpack_one(bytes.try_into().expect("five bytes"));
            let (p, row) = (i as u32 % (width / 2), i as u32 / (width / 2));
            let far = p == 0 && row == 0;
            let want = PixelGroup {
                cb: 512 + 4 * 3,
                y0: if far { 940 } else { 502 - 4 },
                cr: 512,
                y1: 502 - 4,
            };
            assert_eq!(got, want, "pixel group {p} of row {row}");
        }

        // The error is of the samples, not the gained picture: every luma
        // sample one code out but one, which is 200 out.
        let samples = u64::from(width * height);
        let sse = (samples - 1) + 200 * 200;
        let want = psnr_of(sse, samples).expect("a figure");
        let got = shown.psnr.expect("a PSNR is read back");
        assert!((got - want).abs() < 1e-9, "PSNR {got} against {want}");
    }

    /// LAT-01's strip, read on the GPU: two frames whose timestamps do not
    /// agree are still paired by the counter they carry.
    #[test]
    fn frames_with_different_clocks_are_paired_by_their_strip() {
        let Ok(gpu) = crate::gpu::GpuContext::headless() else {
            eprintln!("SKIPPED: no GPU adapter");
            return;
        };
        // 26 cells of 8 pixels; the strip ends at row 90 of 100, 4 rows tall.
        let (width, height) = (208u32, 100u32);
        let with_strip = |counter: u32| {
            frame(width, height, move |p, row| {
                let on = |x: u32| {
                    let cell = x / 8;
                    match cell {
                        0 | 25 => true,
                        1..=24 => counter >> (24 - cell) & 1 == 1,
                        _ => false,
                    }
                };
                let in_strip = (86..90).contains(&row);
                let luma = |x: u32| if in_strip && on(x) { 940 } else { 64 };
                PixelGroup {
                    cb: 512,
                    y0: luma(2 * p),
                    cr: 512,
                    y1: luma(2 * p + 1),
                }
            })
        };
        let pass = DifferencePass::new(&gpu.device);
        let mut tile = DifferenceTile::new(2, 0, 1);
        // raw: counters 40, 41 on a PTP clock; coded: 39, 40 counted from 0.
        for (counter, rtp) in [(40, 1_000_000), (41, 1_001_500)] {
            let raw = uploaded(&gpu, width, height, &with_strip(counter));
            tile.hold(&gpu.device, &gpu.queue, &pass, 0, &raw, rtp);
        }
        for (counter, rtp) in [(39, 0), (40, 1500)] {
            let coded = uploaded(&gpu, width, height, &with_strip(counter));
            tile.hold(&gpu.device, &gpu.queue, &pass, 1, &coded, rtp);
        }
        let shown = settle(&gpu, &pass, &mut tile, 1);
        assert_eq!(shown.state, DifferenceState::Live(MatchedBy::Strip));
        // Frame 40 of each: identical, so the error is none at all.
        assert_eq!(shown.psnr, Some(f64::INFINITY));
        let strips: Vec<Option<u32>> = tile.sides[0]
            .keys()
            .into_iter()
            .map(|(_, key)| key.strip)
            .collect();
        assert_eq!(strips, vec![Some(40), Some(41)]);

        // A frame with no strip reads as none. With no timestamp in
        // common either, it is paired by its picture (MV-32).
        let mut plain = DifferenceTile::new(2, 0, 1);
        let black = uploaded(
            &gpu,
            width,
            height,
            &frame(width, height, |_, _| PixelGroup {
                cb: 512,
                y0: 64,
                cr: 512,
                y1: 64,
            }),
        );
        plain.hold(&gpu.device, &gpu.queue, &pass, 0, &black, 1);
        plain.hold(&gpu.device, &gpu.queue, &pass, 1, &black, 2);
        let shown = settle(&gpu, &pass, &mut plain, 1);
        assert_eq!(shown.state, DifferenceState::Live(MatchedBy::Picture));
        assert_eq!(shown.psnr, Some(f64::INFINITY));
        assert!(plain.sides[0].keys()[0].1.strip.is_none());
    }

    /// MV-32: two senders fed by one source. Their clocks share nothing,
    /// B is a frame behind and coded (a little noise), and the picture
    /// moves: each frame is paired with its own, not its neighbour.
    #[test]
    fn frames_of_two_senders_are_paired_by_their_picture() {
        let Ok(gpu) = crate::gpu::GpuContext::headless() else {
            eprintln!("SKIPPED: no GPU adapter");
            return;
        };
        let (width, height) = (320u32, 180u32);
        // A bright bar that moves 20 pixels a frame; `noise` adds a
        // coding error of a code or two, in a pattern.
        let moving = |n: u32, noise: bool| {
            frame(width, height, move |p, row| {
                let luma = |x: u32| {
                    let bar = (n * 20) % width;
                    let base = if (bar..bar + 40).contains(&x) {
                        800
                    } else {
                        200
                    };
                    (base + if noise { (x + row) % 3 } else { 0 }) as u16
                };
                PixelGroup {
                    cb: 512,
                    y0: luma(2 * p),
                    cr: 512,
                    y1: luma(2 * p + 1),
                }
            })
        };
        let pass = DifferencePass::new(&gpu.device);
        let mut tile = DifferenceTile::new(2, 0, 1);
        for n in 3..9u32 {
            let a = uploaded(&gpu, width, height, &moving(n, false));
            tile.hold(&gpu.device, &gpu.queue, &pass, 0, &a, 1_000_000 + n * 1500);
        }
        for n in 2..8u32 {
            let b = uploaded(&gpu, width, height, &moving(n, true));
            tile.hold(&gpu.device, &gpu.queue, &pass, 1, &b, 7 + n * 1500);
        }
        let shown = settle(&gpu, &pass, &mut tile, 1);
        assert_eq!(shown.state, DifferenceState::Live(MatchedBy::Picture));
        // Frame 7 of each — A's second newest, B's newest — so the error
        // is the noise alone: 0, 1 or 2 codes, nowhere near a moved bar.
        let psnr = shown.psnr.expect("measured");
        assert!(psnr > 50.0, "paired with a neighbour: {psnr} dB");
        let (a, b) = (tile.sides[0].keys(), tile.sides[1].keys());
        let (i, j, _) = pair(
            &a.iter().map(|(_, key)| key.clone()).collect::<Vec<_>>(),
            &b.iter().map(|(_, key)| key.clone()).collect::<Vec<_>>(),
        )
        .expect("a pair");
        assert_eq!(
            (a[i].1.rtp, b[j].1.rtp),
            (1_000_000 + 7 * 1500, 7 + 7 * 1500)
        );

        // The thumbnail is each cell's mean luma: a cell wholly in the bar
        // of frame 3 (x 60..100) reads 800.
        let thumb = a[0].1.thumb.clone().expect("read back");
        assert_eq!(thumb.len(), THUMB_CELLS);
        assert_eq!(thumb[7], 800, "cell 7 is x 70..80");
        assert_eq!(thumb[0], 200);
    }

    /// MV-23's rule for a tile of two sources: live only while both are,
    /// and naming the one that is not.
    #[test]
    fn a_difference_is_black_while_either_side_has_no_signal() {
        let Ok(gpu) = crate::gpu::GpuContext::headless() else {
            eprintln!("SKIPPED: no GPU adapter");
            return;
        };
        let pass = DifferencePass::new(&gpu.device);
        let mut tile = DifferenceTile::new(2, 0, 1);
        let bytes = frame(16, 2, |_, _| PixelGroup::default());
        let a = uploaded(&gpu, 16, 2, &bytes);
        tile.hold(&gpu.device, &gpu.queue, &pass, 0, &a, 7);
        tile.hold(&gpu.device, &gpu.queue, &pass, 1, &a, 7);
        let now = Instant::now();
        for (a_live, b_live, want) in [
            (true, true, DifferenceState::Live(MatchedBy::Timestamp)),
            (false, true, DifferenceState::Missing { a: true, b: false }),
            (true, false, DifferenceState::Missing { a: false, b: true }),
            (false, false, DifferenceState::Missing { a: true, b: true }),
        ] {
            let shown = tile.update(
                &gpu.device,
                &gpu.queue,
                &pass,
                a_live,
                b_live,
                1,
                false,
                now,
            );
            assert_eq!(shown.state, want);
            assert_eq!(tile.live, a_live && b_live);
            assert_eq!(shown.psnr, None, "PSNR is off");
        }
        // Different rasters cannot be subtracted, and say so.
        let wide = uploaded(&gpu, 32, 2, &frame(32, 2, |_, _| PixelGroup::default()));
        tile.hold(&gpu.device, &gpu.queue, &pass, 1, &wide, 7);
        let shown = tile.update(&gpu.device, &gpu.queue, &pass, true, true, 1, false, now);
        assert_eq!(
            shown.state,
            DifferenceState::Sizes {
                a: (16, 2),
                b: (32, 2)
            }
        );
    }

    #[test]
    fn psnr_is_luma_peak_1023() {
        assert_eq!(psnr_of(0, 0), None);
        assert_eq!(psnr_of(0, 100), Some(f64::INFINITY));
        // Every sample one code out: MSE 1, PSNR 20·log10(1023).
        let one = psnr_of(100, 100).expect("a figure");
        assert!((one - 60.198).abs() < 0.001, "{one}");
        // Four codes out on every sample: 12 dB less.
        let four = psnr_of(1600, 100).expect("a figure");
        assert!((one - four - 12.041).abs() < 0.001, "{four}");
    }

    /// MV-32: the log hears of a change at once, and of a live tile's
    /// PSNR every ten seconds, and nothing in between.
    #[test]
    fn the_log_hears_of_changes_and_a_live_psnr_now_and_then() {
        let mut tile = DifferenceTile::new(2, 3, 4);
        let at = Instant::now();
        let shown = |state, psnr| DifferenceDisplay {
            tile: 2,
            state,
            psnr,
        };
        let missing = shown(DifferenceState::Missing { a: false, b: true }, None);
        assert_eq!(
            tile.report(&missing, at).as_deref(),
            Some("NO SIGNAL — B has no signal")
        );
        assert_eq!(
            tile.report(&missing, at + REPORT_EVERY * 3),
            None,
            "unchanged"
        );
        let live = shown(DifferenceState::Live(MatchedBy::Timestamp), Some(36.94));
        let then = at + Duration::from_secs(1);
        assert_eq!(
            tile.report(&live, then).as_deref(),
            Some("live, matched by RTP timestamp, PSNR Y 36.9 dB")
        );
        assert_eq!(tile.report(&live, then + Duration::from_secs(9)), None);
        assert!(tile.report(&live, then + REPORT_EVERY).is_some());
        let unmatched = shown(DifferenceState::Unmatched, None);
        assert!(tile
            .report(&unmatched, then + REPORT_EVERY)
            .is_some_and(|line| line.contains("share no frame")));
    }

    #[test]
    fn psnr_is_over_the_last_second() {
        let start = Instant::now();
        let mut meter = PsnrMeter::default();
        meter.record(start, 1600, 100);
        meter.record(start + Duration::from_millis(500), 0, 100);
        let both = meter
            .psnr(start + Duration::from_millis(600))
            .expect("two frames");
        assert!((both - psnr_of(1600, 200).expect("a figure")).abs() < 1e-9);
        // The first has gone out of the window; the second was exact.
        assert_eq!(
            meter.psnr(start + Duration::from_millis(1200)),
            Some(f64::INFINITY)
        );
        assert_eq!(meter.psnr(start + Duration::from_secs(3)), None);
    }
}
