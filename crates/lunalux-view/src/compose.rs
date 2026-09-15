//! The wall, composed into three 10-bit planes on the GPU.
//!
//! One [`WallCompositor`] owns everything the re-send's picture needs: the
//! two compute pipelines of `shaders/compose_wall_ycbcr444_10.wgsl`, one
//! set of imported plane textures per frame-pool slot, and the bind groups
//! that join a tile's source bytes to them. It reads the very buffers the
//! window's unpack pass reads — one upload, two consumers — and writes the
//! very surfaces the codec plugin will encode from.
//!
//! ```text
//!   received frame ──upload──▶ src buffer ─┬─▶ unpack  ─▶ RGBA8 ─▶ window
//!                              (once)      └─▶ compose ─▶ Y/Cb/Cr ─▶ IOSurfaces
//!                                                                    │
//!                                                     PlanarFrame ───┘
//!                                                          │
//!                                             submit_planar ─▶ encoder ─▶ wire
//! ```
//!
//! **Nothing on that diagram is a copy through host memory.** The upload is
//! the one the window was already paying; the compose writes plane memory
//! the codec addresses directly; and the encoder is handed the surfaces
//! rather than bytes.
//!
//! # The wall's raster is not the window's
//!
//! A window is resizable and a 2110 flow's raster is not, so the composed
//! wall has a raster of its own and the layout's fractional rectangles are
//! resolved against *that*. Two consequences worth stating: dragging the
//! window does not disturb the stream, and a wall re-sent at 1080p looks
//! the same whatever size the operator happens to have the window.
//!
//! # Why bind groups are cached per (slot, tile)
//!
//! A bind group names a uniform, a source buffer and three plane views.
//! The planes vary by pool slot and the source varies by tile, so the
//! product is small and fixed — three slots by nine tiles at the largest
//! preset — and building them once beats building 60 a second for no
//! reason. They are dropped and rebuilt when a tile's source buffer is
//! replaced, which is exactly when its geometry changes
//! ([`WallCompositor::invalidate`]).

use std::num::NonZeroU64;

use thiserror::Error;

#[cfg(target_os = "macos")]
use crate::interop::{InteropError, PlaneTextures, PLANE_FORMAT};
// Used by `record` and `prepare_labels`, both of which are the Darwin
// path — the same gate the plane imports above carry.
#[cfg(target_os = "macos")]
use crate::labels::LabelRun;

/// The shared WGSL, compiled in rather than loaded at runtime — ADR
/// 0004's rule, the same one `unpack.rs` states.
pub const COMPOSE_WGSL: &str = include_str!("../../../shaders/compose_wall_ycbcr444_10.wgsl");

const COMPOSE_ENTRY: &str = "compose";
const CLEAR_ENTRY: &str = "clear";
/// MV-04's text pass. A third entry point on the same pipeline layout, so
/// it runs in the same compute pass as the other two.
const LABEL_ENTRY: &str = "label";

/// Characters a label's glyph buffer is first sized for. Longer labels
/// grow it once and keep it; the point is that no frame in a steady run
/// allocates.
const LABEL_CHARS_HINT: u32 = 32;

/// Must match `@workgroup_size(8, 8)` in the shader.
const WORKGROUP: (u32, u32) = (8, 8);

/// Bytes in the shader's `Tile` uniform block: eight `u32`s.
const TILE_UNIFORM_BYTES: u64 = 32;

/// Why a wall could not be composed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ComposeError {
    #[error(
        "a wall of {width}x{height} is not a raster: both must be non-zero and the width even"
    )]
    InvalidRaster { width: u32, height: u32 },
    #[error("{width}x{height} exceeds this GPU's maximum 2D texture dimension of {max}")]
    TooLargeForGpu { width: u32, height: u32, max: u32 },
    #[cfg(target_os = "macos")]
    #[error("the wall's planes could not be imported: {0}")]
    Import(#[from] InteropError),
    #[error(
        "composing a wall into platform surfaces is a Darwin path (ADR 0025), and this is not \
         Darwin"
    )]
    Unsupported,
}

/// One tile's contribution to a composed frame.
///
/// Borrowed for the duration of a [`WallCompositor::record`] call, because
/// the source buffer belongs to that tile's [`crate::unpack::Unpacker`] and
/// nothing here should own a second reference to it.
pub struct TileSource<'a> {
    /// Which stream this is, in the order the window holds them. The index
    /// bind groups are cached under.
    pub stream: usize,
    /// The tile's wire bytes on the GPU — `Unpacker::source_buffer`.
    pub source: &'a wgpu::Buffer,
    pub src_width: u32,
    pub src_height: u32,
    /// Where it lands in the wall raster, letterboxed already: x, y,
    /// width, height in pixels.
    pub dst: (u32, u32, u32, u32),
}

/// The wall's compose pass, and the planes it writes.
pub struct WallCompositor {
    width: u32,
    height: u32,
    compose: wgpu::ComputePipeline,
    clear: wgpu::ComputePipeline,
    label: wgpu::ComputePipeline,
    bind_layout: wgpu::BindGroupLayout,
    /// One uniform per stream plus one for the clear pass, because every
    /// dispatch in a pass reads its own block: sharing one buffer would
    /// have every tile composed with the last tile's rectangle.
    uniforms: Vec<wgpu::Buffer>,
    clear_uniform: wgpu::Buffer,
    /// A storage buffer the clear pass binds and never reads.
    ///
    /// A bind group must fill every entry its layout declares, and the
    /// clear entry point shares the layout with `compose` because sharing
    /// it is what lets one pass run both pipelines. Binding a *tile's*
    /// buffer here would work right up until there were no tiles — which
    /// is the empty wall, the one case the clear exists for.
    clear_source: wgpu::Buffer,
    /// Imported plane textures, indexed by frame-pool slot.
    #[cfg(target_os = "macos")]
    slots: Vec<Option<PlaneTextures>>,
    /// `bind[slot][stream]`, built on first use and dropped by
    /// [`Self::invalidate`].
    bind: Vec<Vec<Option<wgpu::BindGroup>>>,
    streams: usize,
    /// One entry per label run — see [`crate::labels::RUNS_PER_TILE`].
    /// Each holds the text it last uploaded, so a wall whose words have
    /// not changed uploads nothing.
    label_runs: Vec<LabelSlot>,
    label_uniforms: Vec<wgpu::Buffer>,
    /// `label_bind[slot][run]`, on the same terms as `bind`.
    label_bind: Vec<Vec<Option<wgpu::BindGroup>>>,
    /// Where glyph rows are packed before they are written. One buffer
    /// reused for every run, because packing on the frame path must not
    /// allocate.
    pack: Vec<u32>,
}

/// What one label run has on the GPU, and what is in it.
struct LabelSlot {
    /// The text this run's buffer currently holds, and how much of it.
    /// Compared before every upload: labels change when an operator
    /// renames a tile, which is to say almost never.
    text: String,
    chars: u32,
    buffer: wgpu::Buffer,
    /// Characters `buffer` has room for.
    capacity: u32,
}

impl WallCompositor {
    /// Compile the shader and allocate for a wall of this raster, feeding
    /// `slots` frame-pool slots and at most `streams` tiles.
    ///
    /// `label_tiles` is how many *layout* tiles may carry words, which is
    /// not the same number as `streams`: a tile with nothing routed to it
    /// has no stream and still says its name and `NO SIGNAL`. Sizing the
    /// label state here rather than growing it per frame is the same rule
    /// the uniforms follow.
    pub fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        slots: usize,
        streams: usize,
        label_tiles: usize,
    ) -> Result<Self, ComposeError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) {
            return Err(ComposeError::InvalidRaster { width, height });
        }
        let max = device.limits().max_texture_dimension_2d;
        if width > max || height > max {
            return Err(ComposeError::TooLargeForGpu { width, height, max });
        }

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compose_wall_ycbcr444_10"),
            source: wgpu::ShaderSource::Wgsl(COMPOSE_WGSL.into()),
        });
        let bind_layout = bind_group_layout(device);
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compose_wall bindings"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let pipeline = |entry: &str| {
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("compose_wall"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some(entry),
                compilation_options: Default::default(),
                cache: None,
            })
        };

        let uniforms = (0..streams.max(1))
            .map(|stream| uniform_buffer(device, &format!("compose_wall tile {stream}")))
            .collect();
        let runs = label_tiles * crate::labels::RUNS_PER_TILE;
        let label_runs = (0..runs)
            .map(|run| LabelSlot::new(device, run, LABEL_CHARS_HINT))
            .collect();
        let label_uniforms = (0..runs)
            .map(|run| uniform_buffer(device, &format!("compose_wall label {run}")))
            .collect();

        Ok(Self {
            width,
            height,
            compose: pipeline(COMPOSE_ENTRY),
            clear: pipeline(CLEAR_ENTRY),
            label: pipeline(LABEL_ENTRY),
            bind_layout,
            uniforms,
            clear_uniform: uniform_buffer(device, "compose_wall clear"),
            clear_source: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("compose_wall clear source (never read)"),
                size: 16,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            }),
            #[cfg(target_os = "macos")]
            slots: (0..slots).map(|_| None).collect(),
            bind: vec![vec![None; streams.max(1)]; slots],
            streams: streams.max(1),
            label_runs,
            label_uniforms,
            label_bind: vec![vec![None; runs]; slots],
            pack: Vec::with_capacity(
                LABEL_CHARS_HINT as usize * st2110_core::font::GLYPH_ROWS as usize,
            ),
        })
    }

    /// The raster the wall is composed at.
    pub fn raster(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Import one frame-pool slot's three surfaces, once.
    ///
    /// Called with every slot before the first frame is composed: the
    /// import is a real allocation, and a producer that did it per frame
    /// would be allocating 60 times a second on the path this brief exists
    /// to make free.
    ///
    /// # Safety
    ///
    /// `handles` must be live `IOSurfaceRef`s that outlive this
    /// compositor — which is what a `lunalux_stream::PlanarFramePool` kept
    /// alive alongside it guarantees.
    #[cfg(target_os = "macos")]
    pub unsafe fn bind_slot(
        &mut self,
        device: &wgpu::Device,
        slot: usize,
        handles: [*mut std::ffi::c_void; 3],
        samples: [usize; 3],
        rows: [u32; 3],
    ) -> Result<(), ComposeError> {
        if slot >= self.slots.len() {
            self.slots.resize_with(slot + 1, || None);
            self.bind.resize_with(slot + 1, || vec![None; self.streams]);
        }
        let runs = self.label_runs.len();
        if slot >= self.label_bind.len() {
            self.label_bind.resize_with(slot + 1, || vec![None; runs]);
        }
        self.slots[slot] = Some(unsafe { PlaneTextures::import(device, handles, samples, rows)? });
        // Any bind group naming this slot's old planes is now wrong — the
        // label runs' as much as the tiles'.
        self.bind[slot].iter_mut().for_each(|entry| *entry = None);
        self.label_bind[slot]
            .iter_mut()
            .for_each(|entry| *entry = None);
        Ok(())
    }

    /// Forget every bind group that names this tile's source buffer.
    ///
    /// Called when a tile's [`crate::unpack::Unpacker`] is created or
    /// resized, because both replace the buffer a cached bind group is
    /// still pointing at.
    pub fn invalidate(&mut self, stream: usize) {
        for slot in &mut self.bind {
            if let Some(entry) = slot.get_mut(stream) {
                *entry = None;
            }
        }
    }

    /// Forget everything: a different set of streams is being shown.
    ///
    /// A rebind is when the wall's tiles change wholesale (MV-01's patch
    /// replaces the engine), so it is also the moment to grow the uniform
    /// set — allocated here because a rebind is rare and a buffer created
    /// inside [`Self::record`] would be an allocation on the frame path.
    pub fn invalidate_all(&mut self, device: &wgpu::Device, streams: usize, label_tiles: usize) {
        self.streams = streams.max(1);
        for slot in &mut self.bind {
            *slot = vec![None; self.streams];
        }
        while self.uniforms.len() < self.streams {
            let label = format!("compose_wall tile {}", self.uniforms.len());
            self.uniforms.push(uniform_buffer(device, &label));
        }

        let runs = label_tiles * crate::labels::RUNS_PER_TILE;
        while self.label_runs.len() < runs {
            let run = self.label_runs.len();
            self.label_runs
                .push(LabelSlot::new(device, run, LABEL_CHARS_HINT));
            self.label_uniforms
                .push(uniform_buffer(device, &format!("compose_wall label {run}")));
        }
        // Not truncated when the layout shrinks: the buffers are a few
        // hundred bytes each and a wall that grew back would pay for them
        // again on the frame path, which is the one place that must not.
        let held = self.label_runs.len();
        for slot in &mut self.label_bind {
            *slot = vec![None; held];
        }
    }

    /// Record one frame's compose into `encoder`, writing the planes of
    /// `slot`.
    ///
    /// The clear runs first and covers the whole raster, so the gaps
    /// between tiles, the letterbox bars and every tile nothing is routed
    /// to come out legal black rather than whatever the last frame left
    /// there. **A wall with no tiles at all is therefore a legal picture
    /// and not an error**, which is what MV-02's acceptance asks for.
    #[cfg(target_os = "macos")]
    pub fn record(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        slot: usize,
        tiles: &[TileSource<'_>],
        labels: &[LabelRun<'_>],
    ) -> Result<(), ComposeError> {
        // Checked before the labels are prepared, because preparing them
        // wants `&mut self` and the plane views borrow it for the rest of
        // this function. The second lookup is the same answer.
        if !self.slots.get(slot).is_some_and(Option::is_some) {
            return Err(ComposeError::Unsupported);
        }
        self.prepare_labels(device, queue, labels);
        let Some(planes) = self.slots.get(slot).and_then(Option::as_ref) else {
            return Err(ComposeError::Unsupported);
        };
        let views = planes.views();

        // Every uniform is written before the pass begins: a
        // `write_buffer` between two dispatches of one compute pass is not
        // ordered against them, and the symptom would be tiles composed
        // with each other's rectangles — occasionally, and never in a
        // debugger.
        queue.write_buffer(
            &self.clear_uniform,
            0,
            &tile_uniform([0, 0, self.width, self.height, 0, 0, 0, 0]),
        );
        for tile in tiles {
            let Some(uniform) = self.uniforms.get(tile.stream) else {
                continue;
            };
            let (x, y, w, h) = tile.dst;
            queue.write_buffer(
                uniform,
                0,
                &tile_uniform([
                    x,
                    y,
                    w,
                    h,
                    tile.src_width,
                    tile.src_height,
                    tile.src_width / 2,
                    0,
                ]),
            );
        }

        let clear_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compose_wall clear"),
            layout: &self.bind_layout,
            entries: &[
                binding(0, self.clear_uniform.as_entire_binding()),
                // The clear reads no source; see `clear_source`.
                binding(1, self.clear_source.as_entire_binding()),
                binding(2, wgpu::BindingResource::TextureView(&views[0])),
                binding(3, wgpu::BindingResource::TextureView(&views[1])),
                binding(4, wgpu::BindingResource::TextureView(&views[2])),
            ],
        });

        // Bind groups for the tiles, built outside the pass because
        // creating one borrows the device while a pass borrows the
        // encoder.
        for tile in tiles {
            if tile.stream >= self.streams {
                continue;
            }
            if self.bind[slot][tile.stream].is_some() {
                continue;
            }
            let Some(uniform) = self.uniforms.get(tile.stream) else {
                continue;
            };
            self.bind[slot][tile.stream] =
                Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("compose_wall tile"),
                    layout: &self.bind_layout,
                    entries: &[
                        binding(0, uniform.as_entire_binding()),
                        binding(1, tile.source.as_entire_binding()),
                        binding(2, wgpu::BindingResource::TextureView(&views[0])),
                        binding(3, wgpu::BindingResource::TextureView(&views[1])),
                        binding(4, wgpu::BindingResource::TextureView(&views[2])),
                    ],
                }));
        }

        for run in labels {
            let Some(entry) = self.label_bind[slot].get(run.index) else {
                continue;
            };
            if entry.is_some() {
                continue;
            }
            let (Some(uniform), Some(state)) = (
                self.label_uniforms.get(run.index),
                self.label_runs.get(run.index),
            ) else {
                continue;
            };
            self.label_bind[slot][run.index] =
                Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("compose_wall label"),
                    layout: &self.bind_layout,
                    entries: &[
                        binding(0, uniform.as_entire_binding()),
                        // Where `compose` binds a tile's wire bytes, the
                        // text pass binds this run's glyph rows.
                        binding(1, state.buffer.as_entire_binding()),
                        binding(2, wgpu::BindingResource::TextureView(&views[0])),
                        binding(3, wgpu::BindingResource::TextureView(&views[1])),
                        binding(4, wgpu::BindingResource::TextureView(&views[2])),
                    ],
                }));
        }

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("compose_wall"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.clear);
        pass.set_bind_group(0, &clear_bind, &[]);
        let (gx, gy) = groups(self.width, self.height);
        pass.dispatch_workgroups(gx, gy, 1);

        pass.set_pipeline(&self.compose);
        for tile in tiles {
            let Some(bind) = self
                .bind
                .get(slot)
                .and_then(|slot| slot.get(tile.stream))
                .and_then(Option::as_ref)
            else {
                continue;
            };
            let (_, _, w, h) = tile.dst;
            if w == 0 || h == 0 {
                continue;
            }
            pass.set_bind_group(0, bind, &[]);
            let (gx, gy) = groups(w, h);
            pass.dispatch_workgroups(gx, gy, 1);
        }

        // The words go on last, over the pictures — a label drawn under a
        // tile would be a label nobody can read.
        pass.set_pipeline(&self.label);
        for run in labels {
            let Some(bind) = self
                .label_bind
                .get(slot)
                .and_then(|slot| slot.get(run.index))
                .and_then(Option::as_ref)
            else {
                continue;
            };
            let (_, _, w, h) = run.rect;
            if w == 0 || h == 0 || run.chars == 0 {
                continue;
            }
            pass.set_bind_group(0, bind, &[]);
            let (gx, gy) = groups(w, h);
            pass.dispatch_workgroups(gx, gy, 1);
        }
        Ok(())
    }

    /// Upload what this frame's labels need, before the pass begins.
    ///
    /// Two uploads per run and both conditional: the uniform is written
    /// every frame because a tile's rectangle moves with the layout, and
    /// the glyph rows are written **only when the text changed**, which on
    /// a wall nobody is renaming is never. That is what keeps the text
    /// pass off the compose cpu number.
    ///
    /// Every write lands here rather than between two dispatches for the
    /// reason the tile uniforms give: a `write_buffer` inside a compute
    /// pass is not ordered against it, and the symptom would be labels
    /// drawn with each other's rectangles.
    #[cfg(target_os = "macos")]
    fn prepare_labels(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        labels: &[LabelRun<'_>],
    ) {
        for run in labels {
            let Some(state) = self.label_runs.get_mut(run.index) else {
                continue;
            };
            if state.text != run.text || state.chars != run.chars {
                crate::labels::pack_glyph_rows(run.text, run.chars, &mut self.pack);
                if run.chars > state.capacity {
                    // A longer label than this run has ever held. Rebuild
                    // the buffer once — and every bind group naming the
                    // old one is now wrong.
                    *state = LabelSlot::new(device, run.index, run.chars);
                    for slot in &mut self.label_bind {
                        if let Some(entry) = slot.get_mut(run.index) {
                            *entry = None;
                        }
                    }
                }
                let bytes: Vec<u8> = self.pack.iter().flat_map(|w| w.to_le_bytes()).collect();
                queue.write_buffer(&state.buffer, 0, &bytes);
                state.text.clear();
                state.text.push_str(run.text);
                state.chars = run.chars;
            }
            let Some(uniform) = self.label_uniforms.get(run.index) else {
                continue;
            };
            let (x, y, w, h) = run.rect;
            queue.write_buffer(
                uniform,
                0,
                &tile_uniform([x, y, w, h, run.chars, run.scale, run.luma, 0]),
            );
        }
    }

    /// The plane views of one slot, for a test that wants to read what was
    /// composed without going near an `IOSurface`'s CPU mapping.
    #[cfg(target_os = "macos")]
    pub fn plane_views(&self, slot: usize) -> Option<&[wgpu::TextureView; 3]> {
        self.slots
            .get(slot)
            .and_then(Option::as_ref)
            .map(PlaneTextures::views)
    }
}

fn groups(width: u32, height: u32) -> (u32, u32) {
    (width.div_ceil(WORKGROUP.0), height.div_ceil(WORKGROUP.1))
}

fn binding(slot: u32, resource: wgpu::BindingResource<'_>) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding: slot,
        resource,
    }
}

/// The eight `u32`s of the shader's `Tile` block, as the bytes
/// `write_buffer` takes.
///
/// Written out rather than transmuted or `bytemuck`ed: it is eight
/// little-endian words, the workspace takes neither dependency, and
/// spelling the encoding means the host and the shader agree about it
/// somewhere a reader can check.
fn tile_uniform(values: [u32; 8]) -> [u8; TILE_UNIFORM_BYTES as usize] {
    let mut out = [0u8; TILE_UNIFORM_BYTES as usize];
    for (word, chunk) in values.iter().zip(out.chunks_exact_mut(4)) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    out
}

fn uniform_buffer(device: &wgpu::Device, label: &str) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: TILE_UNIFORM_BYTES,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let plane = |slot: u32| wgpu::BindGroupLayoutEntry {
        binding: slot,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            #[cfg(target_os = "macos")]
            format: PLANE_FORMAT,
            #[cfg(not(target_os = "macos"))]
            format: wgpu::TextureFormat::R16Unorm,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    };
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("compose_wall bindings"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(TILE_UNIFORM_BYTES),
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            plane(2),
            plane(3),
            plane(4),
        ],
    })
}

impl LabelSlot {
    /// A run's glyph buffer, sized for `chars` characters.
    fn new(device: &wgpu::Device, run: usize, chars: u32) -> Self {
        let capacity = chars.max(1);
        LabelSlot {
            text: String::new(),
            chars: 0,
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(&format!("compose_wall label {run} glyphs")),
                size: u64::from(capacity) * u64::from(st2110_core::font::GLYPH_ROWS) * 4,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            capacity,
        }
    }
}
