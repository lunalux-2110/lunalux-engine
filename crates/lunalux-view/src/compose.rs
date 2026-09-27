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

/// The shared WGSL, compiled in rather than loaded at runtime — ADR
/// 0004's rule, the same one `unpack.rs` states.
pub const COMPOSE_WGSL: &str = include_str!("../../../shaders/compose_wall_ycbcr444_10.wgsl");

const COMPOSE_ENTRY: &str = "compose";
const CLEAR_ENTRY: &str = "clear";
/// MV-09's words pass: the wall's UMDs, painted by egui into
/// [`WallCompositor::overlay_view`] and blended into the planes. A third
/// entry point on the same pipeline layout, so it runs in the same compute
/// pass as the other two.
const OVERLAY_ENTRY: &str = "overlay";

/// What egui paints the wall's words into: 8-bit gamma-coded RGBA, which
/// is what egui draws in everywhere, and plenty for white text on a black
/// plate — the pictures under it keep all ten of their bits.
pub const OVERLAY_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// A texture-to-buffer copy's row pitch must be a multiple of this.
const COPY_ALIGN: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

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
    overlay: wgpu::ComputePipeline,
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
    /// The wall's words (MV-09): egui paints them here, at the wall's
    /// raster, with the same painter the window uses.
    overlay_texture: wgpu::Texture,
    overlay_view: wgpu::TextureView,
    /// The same pixels where the shader can read them. The pipeline layout
    /// binds a storage buffer at binding 1 — a tile's wire bytes for
    /// `compose` — and sharing that layout is what lets the words go in
    /// the same pass as the pictures, so the texture is copied here on the
    /// GPU rather than bound as a texture.
    overlay_buffer: wgpu::Buffer,
    /// `overlay_buffer`'s row pitch in `u32`s: the width, rounded up to
    /// the copy's row alignment.
    overlay_stride: u32,
    overlay_uniform: wgpu::Buffer,
    /// `overlay_bind[slot]`, on the same terms as `bind`.
    overlay_bind: Vec<Option<wgpu::BindGroup>>,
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
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let overlay_view = overlay_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let overlay_stride = overlay_row_bytes(width) / 4;
        let overlay_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("compose_wall words, as the shader reads them"),
            size: u64::from(overlay_row_bytes(width)) * u64::from(height),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            width,
            height,
            compose: pipeline(COMPOSE_ENTRY),
            clear: pipeline(CLEAR_ENTRY),
            overlay: pipeline(OVERLAY_ENTRY),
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
            overlay_texture,
            overlay_view,
            overlay_buffer,
            overlay_stride,
            overlay_uniform: uniform_buffer(device, "compose_wall words"),
            overlay_bind: vec![None; slots],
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
        if slot >= self.slots.len() {
            self.slots.resize_with(slot + 1, || None);
            self.bind.resize_with(slot + 1, || vec![None; self.streams]);
        }
        if slot >= self.overlay_bind.len() {
            self.overlay_bind.resize_with(slot + 1, || None);
        }
        self.slots[slot] = Some(unsafe { PlaneTextures::import(device, handles, samples, rows)? });
        // Any bind group naming this slot's old planes is now wrong — the
        // words' as much as the tiles'.
        self.bind[slot].iter_mut().for_each(|entry| *entry = None);
        self.overlay_bind[slot] = None;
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
    /// over the pictures, last, so a UMD is never under a tile.
    #[cfg(target_os = "macos")]
    pub fn record(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        slot: usize,
        tiles: &[TileSource<'_>],
        words: bool,
    ) -> Result<(), ComposeError> {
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

        if words {
            queue.write_buffer(
                &self.overlay_uniform,
                0,
                &tile_uniform([0, 0, self.width, self.height, 0, 0, self.overlay_stride, 0]),
            );
            if self.overlay_bind.len() <= slot {
                self.overlay_bind.resize_with(slot + 1, || None);
            }
            if self.overlay_bind[slot].is_none() {
                self.overlay_bind[slot] =
                    Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("compose_wall words"),
                        layout: &self.bind_layout,
                        entries: &[
                            binding(0, self.overlay_uniform.as_entire_binding()),
                            // Where `compose` binds a tile's wire bytes, the
                            // words pass binds the painted words.
                            binding(1, self.overlay_buffer.as_entire_binding()),
                            binding(2, wgpu::BindingResource::TextureView(&views[0])),
                            binding(3, wgpu::BindingResource::TextureView(&views[1])),
                            binding(4, wgpu::BindingResource::TextureView(&views[2])),
                        ],
                    }));
            }
            // On the GPU, before the pass: what egui painted, where the
            // shader can read it. The paint was submitted ahead of this
            // encoder, so queue order puts it first.
            encoder.copy_texture_to_buffer(
                self.overlay_texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.overlay_buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(overlay_row_bytes(self.width)),
                        rows_per_image: Some(self.height),
                    },
                },
                wgpu::Extent3d {
                    width: self.width,
                    height: self.height,
                    depth_or_array_layers: 1,
                },
            );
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

        // The words go on last, over the pictures — a UMD drawn under a
        // tile would be a UMD nobody can read.
        if let Some(bind) = words
            .then(|| self.overlay_bind.get(slot).and_then(Option::as_ref))
            .flatten()
        {
            pass.set_pipeline(&self.overlay);
            pass.set_bind_group(0, bind, &[]);
            let (gx, gy) = groups(self.width, self.height);
            pass.dispatch_workgroups(gx, gy, 1);
        }
        Ok(())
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

/// A row of the words' buffer in bytes: four per pixel, rounded up to what
/// a texture-to-buffer copy allows.
fn overlay_row_bytes(width: u32) -> u32 {
    (width * 4).div_ceil(COPY_ALIGN) * COPY_ALIGN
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
