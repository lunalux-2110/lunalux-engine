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

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::gpu_timing::{GpuTimer, Stage};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::interop::{InteropError, PlaneTextures, PLANE_FORMAT};

/// The shared WGSL, compiled in rather than loaded at runtime — ADR
/// 0004's rule, the same one `unpack.rs` states.
pub const COMPOSE_WGSL: &str = include_str!("../../../shaders/compose_wall_ycbcr444_10.wgsl");

const COMPOSE_ENTRY: &str = "compose";
const CLEAR_ENTRY: &str = "clear";
/// MV-09's words pass: the wall's UMDs, painted by egui into
/// [`WallCompositor::overlay_view`] and burnt into the planes. Since MV-19
/// it has a layout of its own — the texture itself, and the blocks the
/// words cover — rather than sharing `compose`'s, which is what used to
/// cost a whole-raster copy of the texture into a buffer every frame.
const BURN_ENTRY: &str = "burn";

/// The words are burnt in blocks of this many pixels square, one workgroup
/// each. Must match `BLOCK` in the shader.
pub(crate) const WORDS_BLOCK: u32 = 8;

/// What egui paints the wall's words into: 8-bit gamma-coded RGBA, which
/// is what egui draws in everywhere, and plenty for white text on a black
/// plate — the pictures under it keep all ten of their bits.
pub const OVERLAY_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Must match `compose`'s and `clear`'s `@workgroup_size(64, 1)` in the
/// shader: a row of a linear plane at a time (MV-19).
const WORKGROUP: (u32, u32) = (64, 1);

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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[error("the wall's planes could not be imported: {0}")]
    Import(#[from] InteropError),
    #[error(
        "composing a wall needs platform surfaces — IOSurfaces (ADR 0025) or dma-bufs (LX-11) \
         — and this platform has neither"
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
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    slots: Vec<Option<PlaneTextures>>,
    /// `bind[slot][stream]`, built on first use and dropped by
    /// [`Self::invalidate`].
    bind: Vec<Vec<Option<wgpu::BindGroup>>>,
    streams: usize,
    /// The wall's words (MV-09): egui paints them here, at the wall's
    /// raster, with the same painter the window uses.
    overlay_texture: wgpu::Texture,
    overlay_view: wgpu::TextureView,
    /// The words' own pipeline and layout (MV-19): the texture read where
    /// it is, and the blocks to burn.
    burn: wgpu::ComputePipeline,
    burn_layout: wgpu::BindGroupLayout,
    burn_uniform: wgpu::Buffer,
    /// The 8x8 blocks the words cover, `x | y << 16`: sized for every
    /// block of the raster, so a change of words never allocates.
    blocks: wgpu::Buffer,
    /// How many of `blocks` are the words'. `None` until
    /// [`Self::set_words`]: a texture painted by a caller that listed no
    /// blocks is burnt whole, as MV-09 did.
    block_count: Option<u32>,
    /// Which painting of the words the texture holds, as
    /// [`Self::set_words`] was told.
    words_version: Option<u64>,
    /// `burn_bind[slot]`, on the same terms as `bind`.
    burn_bind: Vec<Option<wgpu::BindGroup>>,
    /// What each slot's planes were last cleared under (MV-19): the tiles'
    /// rectangles and the words' version, hashed. Everything a tile or a
    /// word does not cover keeps what the clear left there, so while this
    /// is unchanged the clear would write what is already in the slot.
    cleared: Vec<Option<u64>>,
}

impl WallCompositor {
    /// Compile the shader and allocate for a wall of this raster, feeding
    /// `slots` frame-pool slots and at most `streams` tiles.
    ///
    /// The words' texture and buffer are allocated here too, once, at the
    /// wall's raster — a wall's words are painted every frame, and the
    /// frame path must not allocate.
    pub fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        slots: usize,
        streams: usize,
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
        let overlay_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("compose_wall words"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OVERLAY_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let overlay_view = overlay_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let (blocks_x, blocks_y) = words_blocks(width, height);
        let blocks = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("compose_wall words blocks"),
            size: u64::from(blocks_x) * u64::from(blocks_y) * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let burn_layout = burn_group_layout(device);
        let burn_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compose_wall words bindings"),
            bind_group_layouts: &[Some(&burn_layout)],
            immediate_size: 0,
        });
        let burn = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("compose_wall words"),
            layout: Some(&burn_pipeline_layout),
            module: &module,
            entry_point: Some(BURN_ENTRY),
            compilation_options: Default::default(),
            cache: None,
        });

        Ok(Self {
            width,
            height,
            compose: pipeline(COMPOSE_ENTRY),
            clear: pipeline(CLEAR_ENTRY),
            bind_layout,
            uniforms,
            clear_uniform: uniform_buffer(device, "compose_wall clear"),
            clear_source: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("compose_wall clear source (never read)"),
                size: 16,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            }),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            slots: (0..slots).map(|_| None).collect(),
            bind: vec![vec![None; streams.max(1)]; slots],
            streams: streams.max(1),
            overlay_texture,
            overlay_view,
            burn,
            burn_layout,
            burn_uniform: uniform_buffer(device, "compose_wall words"),
            blocks,
            block_count: None,
            words_version: None,
            burn_bind: vec![None; slots],
            cleared: vec![None; slots],
        })
    }

    /// Where egui paints the wall's words — the wall's own raster, cleared
    /// to transparent before each paint. What is opaque there is burnt
    /// into the planes; what is transparent leaves the pictures alone.
    pub fn overlay_view(&self) -> &wgpu::TextureView {
        &self.overlay_view
    }

    /// The same texture, for a test that writes pixels into it directly.
    pub fn overlay_texture(&self) -> &wgpu::Texture {
        &self.overlay_texture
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
        let planes = unsafe { PlaneTextures::import(device, handles, samples, rows)? };
        self.install(slot, planes);
        Ok(())
    }

    /// [`Self::bind_slot`] on Linux (LX-11): one frame-pool slot's three
    /// dma-bufs, imported once.
    ///
    /// Safe where the Darwin call is not: the planes are borrowed as what
    /// they are rather than as raw handles, and each import keeps its
    /// buffer alive for the texture's life.
    #[cfg(target_os = "linux")]
    pub fn bind_slot_dmabufs(
        &mut self,
        device: &wgpu::Device,
        slot: usize,
        planes: &[lunalux_surface::DmaBufPlane; 3],
    ) -> Result<(), ComposeError> {
        let planes = PlaneTextures::import_dmabufs(device, planes)?;
        self.install(slot, planes);
        Ok(())
    }

    /// A slot's planes, imported: from here every bind group naming the
    /// slot is rebuilt and its first frame is cleared.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn install(&mut self, slot: usize, planes: PlaneTextures) {
        if slot >= self.slots.len() {
            self.slots.resize_with(slot + 1, || None);
            self.bind.resize_with(slot + 1, || vec![None; self.streams]);
        }
        if slot >= self.burn_bind.len() {
            self.burn_bind.resize_with(slot + 1, || None);
        }
        if slot >= self.cleared.len() {
            self.cleared.resize(slot + 1, None);
        }
        self.slots[slot] = Some(planes);
        // Any bind group naming this slot's old planes is now wrong — the
        // words' as much as the tiles' — and nothing is known about what
        // the new planes hold.
        self.bind[slot].iter_mut().for_each(|entry| *entry = None);
        self.burn_bind[slot] = None;
        self.cleared[slot] = None;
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
    pub fn invalidate_all(&mut self, device: &wgpu::Device, streams: usize) {
        self.streams = streams.max(1);
        for slot in &mut self.bind {
            *slot = vec![None; self.streams];
        }
        while self.uniforms.len() < self.streams {
            let label = format!("compose_wall tile {}", self.uniforms.len());
            self.uniforms.push(uniform_buffer(device, &label));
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
    ///
    /// `words` says whether to burn in what egui painted into
    /// [`Self::overlay_view`] — which the caller has already submitted —
    /// over the pictures, last, so a UMD is never under a tile. The whole
    /// texture is burnt: this entry point is told nothing about where the
    /// words are, or whether they changed, so it clears every time too.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn record(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        slot: usize,
        tiles: &[TileSource<'_>],
        words: bool,
    ) -> Result<(), ComposeError> {
        let words = if words { Words::Unlisted } else { Words::None };
        self.record_timed(
            device,
            queue,
            encoder,
            slot,
            tiles,
            words,
            &GpuTimer::disabled(),
        )
    }

    /// Which painting of the words [`Self::overlay_view`] holds, as the
    /// last [`Self::set_words`] said.
    pub(crate) fn words_version(&self) -> Option<u64> {
        self.words_version
    }

    /// The words were painted again: `version` names the painting, and
    /// `blocks` are the 8x8 blocks it covers (`x | y << 16`). From here a
    /// [`Words::Version`] of `version` burns those blocks only.
    pub(crate) fn set_words(&mut self, queue: &wgpu::Queue, version: u64, blocks: &[u32]) {
        let (blocks_x, blocks_y) = words_blocks(self.width, self.height);
        let listed = &blocks[..blocks.len().min((blocks_x * blocks_y) as usize)];
        if !listed.is_empty() {
            let bytes: Vec<u8> = listed.iter().flat_map(|b| b.to_le_bytes()).collect();
            queue.write_buffer(&self.blocks, 0, &bytes);
        }
        self.block_count = Some(listed.len() as u32);
        self.words_version = Some(version);
    }

    /// [`Self::record`], for the render thread (MV-19): its passes carry
    /// GPU timestamps — the clear, the tiles and the words are separate
    /// passes so the budget can say which one a wall is paying for — and it
    /// does only the work the frame needs.
    ///
    /// - **The clear runs when the slot's shape changed**: the tiles'
    ///   rectangles, or the words. Everything outside a tile and its words
    ///   is exactly what the last clear left, so clearing again would write
    ///   black over black. A slot never cleared, or last composed with
    ///   [`Words::Unlisted`], is cleared.
    /// - **The words burn only their own blocks** when they are a
    ///   [`Words::Version`] the compositor has a block list for.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_timed(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        slot: usize,
        tiles: &[TileSource<'_>],
        words: Words,
        timer: &GpuTimer,
    ) -> Result<(), ComposeError> {
        let Some(planes) = self.slots.get(slot).and_then(Option::as_ref) else {
            return Err(ComposeError::Unsupported);
        };
        let views = planes.views();

        let shape = match words {
            Words::Unlisted => None,
            Words::None | Words::Version(_) => Some(shape_of(tiles, words)),
        };
        if self.cleared.len() <= slot {
            self.cleared.resize(slot + 1, None);
        }
        let clear = shape.is_none() || self.cleared[slot] != shape;
        self.cleared[slot] = shape;

        // Every uniform is written before the pass begins: a
        // `write_buffer` between two dispatches of one compute pass is not
        // ordered against them, and the symptom would be tiles composed
        // with each other's rectangles — occasionally, and never in a
        // debugger.
        if clear {
            queue.write_buffer(
                &self.clear_uniform,
                0,
                &tile_uniform([0, 0, self.width, self.height, 0, 0, 0, 0]),
            );
        }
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

        // The words: which blocks, if any.
        let (blocks_x, blocks_y) = words_blocks(self.width, self.height);
        let burn = match words {
            Words::None => None,
            Words::Version(version)
                if self.words_version == Some(version) && self.block_count.is_some() =>
            {
                Some((self.block_count.unwrap_or(0), 0))
            }
            // Painted by a caller that listed nothing: every block.
            Words::Version(_) | Words::Unlisted => Some((blocks_x * blocks_y, 1)),
        }
        .filter(|&(count, _)| count > 0);
        if let Some((count, every)) = burn {
            queue.write_buffer(
                &self.burn_uniform,
                0,
                &tile_uniform([0, 0, self.width, self.height, blocks_x, count, every, 0]),
            );
            if self.burn_bind.len() <= slot {
                self.burn_bind.resize_with(slot + 1, || None);
            }
            if self.burn_bind[slot].is_none() {
                self.burn_bind[slot] = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("compose_wall words"),
                    layout: &self.burn_layout,
                    entries: &[
                        binding(0, self.burn_uniform.as_entire_binding()),
                        binding(2, wgpu::BindingResource::TextureView(&views[0])),
                        binding(3, wgpu::BindingResource::TextureView(&views[1])),
                        binding(4, wgpu::BindingResource::TextureView(&views[2])),
                        binding(5, wgpu::BindingResource::TextureView(&self.overlay_view)),
                        binding(6, self.blocks.as_entire_binding()),
                    ],
                }));
            }
        }

        if clear {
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
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("compose_wall clear"),
                timestamp_writes: timer.compute(Stage::Clear),
            });
            pass.set_pipeline(&self.clear);
            pass.set_bind_group(0, &clear_bind, &[]);
            let (gx, gy) = groups(self.width, self.height);
            pass.dispatch_workgroups(gx, gy, 1);
        }

        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("compose_wall"),
                timestamp_writes: timer.compute(Stage::Compose),
            });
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
        }

        // The words go on last, over the pictures — a UMD drawn under a
        // tile would be a UMD nobody can read.
        if let (Some((count, _)), Some(bind)) =
            (burn, self.burn_bind.get(slot).and_then(Option::as_ref))
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("compose_wall words"),
                timestamp_writes: timer.compute(Stage::WordsBurn),
            });
            pass.set_pipeline(&self.burn);
            pass.set_bind_group(0, bind, &[]);
            // One workgroup a block, folded into two dimensions: a
            // dispatch's width is capped at 65535.
            let wide = count.min(MAX_GROUPS);
            pass.dispatch_workgroups(wide, count.div_ceil(wide), 1);
        }
        Ok(())
    }

    /// The plane views of one slot, for a test that wants to read what was
    /// composed without going near an `IOSurface`'s CPU mapping.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn plane_views(&self, slot: usize) -> Option<&[wgpu::TextureView; 3]> {
        self.slots
            .get(slot)
            .and_then(Option::as_ref)
            .map(PlaneTextures::views)
    }

    /// One slot's planes as two bytes a sample (LX-11): what the raw
    /// re-send's pgroup pack reads, on Linux where the CPU cannot map them.
    #[cfg(target_os = "linux")]
    pub(crate) fn plane_bytes(&self, slot: usize) -> Option<&[wgpu::TextureView; 3]> {
        self.slots
            .get(slot)
            .and_then(Option::as_ref)
            .map(PlaneTextures::byte_views)
    }
}

/// What the words pass burns (MV-19).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Words {
    /// Nothing: this output carries no words.
    None,
    /// The whole texture, painted by a caller that says nothing about
    /// where the words are or when they change.
    Unlisted,
    /// The painting [`WallCompositor::set_words`] named, its blocks only.
    Version(u64),
}

/// A dispatch dimension's cap (WebGPU's default limit).
const MAX_GROUPS: u32 = 65535;

/// The raster in words blocks, rounded up.
pub(crate) fn words_blocks(width: u32, height: u32) -> (u32, u32) {
    (width.div_ceil(WORDS_BLOCK), height.div_ceil(WORDS_BLOCK))
}

/// A frame's shape, hashed: the tiles' rectangles and the words. Two
/// frames of one shape leave the same pixels to the clear.
fn shape_of(tiles: &[TileSource<'_>], words: Words) -> u64 {
    // FNV-1a: a few dozen words a frame, no allocation, and a collision
    // costs one frame's gaps rather than anything worse.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |value: u64| {
        for byte in value.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    match words {
        Words::None => eat(0),
        Words::Unlisted => eat(1),
        Words::Version(version) => {
            eat(2);
            eat(version);
        }
    }
    for tile in tiles {
        let (x, y, w, h) = tile.dst;
        eat(tile.stream as u64);
        eat(u64::from(x) | u64::from(y) << 32);
        eat(u64::from(w) | u64::from(h) << 32);
    }
    hash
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

/// The words pass's bindings: the `Tile` uniform, the three planes, the
/// painted words and the blocks they cover.
fn burn_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let plane = |slot: u32| wgpu::BindGroupLayoutEntry {
        binding: slot,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            format: PLANE_FORMAT,
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            format: wgpu::TextureFormat::R16Unorm,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    };
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("compose_wall words bindings"),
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
            plane(2),
            plane(3),
            plane(4),
            wgpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 6,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    })
}

fn bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    let plane = |slot: u32| wgpu::BindGroupLayoutEntry {
        binding: slot,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            format: PLANE_FORMAT,
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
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

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use lunalux_stream::{PlanarFrame, PlanarFramePool};
    use st2110_core::planar::PlanarChroma;

    const W: u32 = 64;
    const H: u32 = 16;

    /// Luma at pixel (x, y) of the slot's Y plane, as a 10-bit code, read
    /// through the frame's own CPU door: the IOSurface's mapping on a Mac,
    /// the dma-buf's diagnostic readback on Linux.
    fn luma(frame: &mut PlanarFrame, x: usize, y: usize) -> u16 {
        let mut code = 0;
        assert!(frame.read_planes(|planes, strides| {
            let at = y * strides[0] + x * 2;
            code = u16::from_le_bytes([planes[0][at], planes[0][at + 1]]) >> 6;
        }));
        code
    }

    /// A one-frame pool of GPU planes and a compositor bound to its slot.
    fn wall(gpu: &crate::gpu::GpuContext) -> (PlanarFramePool, PlanarFrame, WallCompositor) {
        let pool = PlanarFramePool::gpu_resident(W, H, PlanarChroma::Yuv444, 1).expect("a pool");
        let frame = pool.acquire().expect("a slot");
        let mut wall = WallCompositor::new(&gpu.device, W, H, 1, 1).expect("a compositor");
        #[cfg(target_os = "macos")]
        // SAFETY: `frame` outlives `wall` in every test that calls this.
        unsafe {
            wall.bind_slot(
                &gpu.device,
                0,
                frame.surface_handles().expect("surfaces"),
                pool.geometry().plane_samples(),
                pool.geometry().plane_rows(),
            )
            .expect("imports");
        }
        #[cfg(target_os = "linux")]
        wall.bind_slot_dmabufs(&gpu.device, 0, frame.dmabuf_planes().expect("dma-bufs"))
            .expect("imports");
        (pool, frame, wall)
    }

    /// Opaque white over the 8x8 blocks `blocks` of the words texture,
    /// transparent everywhere else.
    fn paint(gpu: &crate::gpu::GpuContext, wall: &WallCompositor, blocks: &[(u32, u32)]) {
        let mut rgba = vec![0u8; (W * H * 4) as usize];
        for &(bx, by) in blocks {
            for y in by * 8..by * 8 + 8 {
                for x in bx * 8..bx * 8 + 8 {
                    let at = ((y * W + x) * 4) as usize;
                    rgba[at..at + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        gpu.queue.write_texture(
            wall.overlay_texture().as_image_copy(),
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(W * 4),
                rows_per_image: Some(H),
            },
            wgpu::Extent3d {
                width: W,
                height: H,
                depth_or_array_layers: 1,
            },
        );
    }

    fn record(gpu: &crate::gpu::GpuContext, wall: &mut WallCompositor, words: Words) {
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        wall.record_timed(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            0,
            &[],
            words,
            &GpuTimer::disabled(),
        )
        .expect("composes");
        gpu.queue.submit([encoder.finish()]);
        crate::gpu::wait_for_gpu(&gpu.device);
    }

    /// MV-19's two cuts at the pixels: the words are burnt only in the
    /// blocks listed for them, and a slot is cleared only when its shape
    /// (here, the words' version) changes.
    #[test]
    fn a_versioned_wall_burns_only_its_blocks_and_clears_only_on_a_new_shape() {
        let Ok(gpu) = crate::gpu::GpuContext::headless() else {
            eprintln!("SKIPPED: no GPU adapter");
            return;
        };
        let (_pool, mut frame, mut wall) = wall(&gpu);
        let (white, black) = (940, 64);

        // Painted in two places, listed in one: only the listed one burns.
        paint(&gpu, &wall, &[(1, 0), (5, 1)]);
        wall.set_words(&gpu.queue, 1, &[1]);
        record(&gpu, &mut wall, Words::Version(1));
        assert_eq!(luma(&mut frame, 12, 4), white, "the listed block is burnt");
        assert_eq!(luma(&mut frame, 44, 12), black, "an unlisted block is not");

        // The same shape again, over a texture that is now transparent: no
        // clear, so what the last frame burnt is still there.
        paint(&gpu, &wall, &[]);
        record(&gpu, &mut wall, Words::Version(1));
        assert_eq!(
            luma(&mut frame, 12, 4),
            white,
            "an unchanged shape is not cleared"
        );

        // New words: the slot is cleared first, then only they are burnt.
        paint(&gpu, &wall, &[(5, 1)]);
        wall.set_words(&gpu.queue, 2, &[5 | 1 << 16]);
        record(&gpu, &mut wall, Words::Version(2));
        assert_eq!(luma(&mut frame, 12, 4), black, "the old words were cleared");
        assert_eq!(luma(&mut frame, 44, 12), white, "the new ones are burnt");
    }
}
