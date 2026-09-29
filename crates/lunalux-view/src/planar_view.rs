//! A compressed stream's decoded planes, on screen with nothing copied
//! (LX-09 on Linux, V-06 on macOS).
//!
//! The packed path a compressed stream took before this module existed was,
//! on a discrete GPU: decode on the GPU → read 16-bit 4:4:4 planes back
//! across PCIe → downsample chroma and pack pgroups on the CPU → upload the
//! pgroups → unpack on the GPU. On the-brain that round trip cost more than
//! a 1080p60 frame interval and the receive queue overflowed behind it. A
//! unified-memory Mac kept up, but paid the same CPU pack and upload for
//! nothing (LX-09 finding 6).
//!
//! Here the decoder writes planes the session allocated
//! ([`lunalux_stream::GpuVideoFrame`]) — dma-bufs on Linux, `IOSurface`s on
//! macOS — and this module imports those same buffers into the window's
//! own `wgpu` device and converts them to the tile's RGBA texture in one
//! compute pass — the `unpack_planar` entry of the shader the packed path
//! uses, so the colour conversion is literally the same function:
//!
//! ```text
//!   Linux: dma-buf ──texture_from_dmabuf_fd──▶ hal texture ──create_texture_from_hal──▶ wgpu::Texture
//!   macOS: IOSurface ──newTextureWithDescriptor:iosurface:──▶ MTLTexture ──(interop)──▶ wgpu::Texture
//!   3 planes ──unpack_planar──▶ the tile's RGBA texture ──▶ blit, exactly as before
//! ```
//!
//! The two imports differ only in [`platform`]; everything else here is
//! one implementation.
//!
//! # Imports are cached per buffer
//!
//! A frame's planes come out of a small fixed pool, so the same few buffers
//! come round again and again. Importing one is a real allocation (on
//! Linux a `vkCreateImage` plus a `vkAllocateMemory`, which C-11 priced at
//! about a millisecond per frame of three planes), so each buffer is
//! imported once and found again by an identity that cannot be reused
//! while the import lives: on Linux the dma-buf's inode (C-11's key — an
//! fd number can be reused, an inode cannot while the buffer lives, and
//! the import holds its own duplicate descriptor that keeps it alive); on
//! macOS the `IOSurfaceRef` itself, which the imported Metal texture
//! retains.
//!
//! # A wall that re-sends still gets pgroups (macOS)
//!
//! The Mac multiviewer's re-send compositor reads each tile's *pgroups*
//! from the unpacker's source buffer — one upload, two consumers
//! (`compose`). A tile fed GPU planes has no upload, so when the window
//! re-sends, the same imported planes are also packed into that buffer on
//! the GPU (`pack_planar` below): the ST 2110-20 bytes the session would
//! have packed on the CPU, bit for bit (`st2110_core::planar::pack_from_planar`
//! after taking the even chroma columns), with nothing read back. A window
//! that does not re-send skips the pass.
//!
//! # When the import is not available
//!
//! A window whose device will not import the planes still shows the
//! picture: the planes are read back through the diagnostic door and
//! written into textures of this module's own. That is the staging copy
//! the module exists to avoid, so it is said once, by name, and never
//! silently taken.

use lunalux_stream::GpuVideoFrame;

use crate::gpu_timing::{GpuTimer, Stage};
use crate::unpack::{Unpacker, OUTPUT_FORMAT, UNPACK_WGSL};

/// The compute entry point in [`UNPACK_WGSL`] this module runs.
const ENTRY_POINT: &str = "unpack_planar";

/// Must match `@workgroup_size(8, 8)` in the shader.
const WORKGROUP: u32 = 8;

/// A new session's pool arrives with new buffers; once a tile has cached
/// this many, it forgets them all rather than grow without bound.
const MAX_IMPORTS: usize = 32;

/// The planes-to-pgroups pass a re-sending window runs (see the module
/// docs). Its own small module rather than an entry of the shared unpack
/// library: nothing but this pass wants pgroups written on the GPU.
///
/// One invocation per 32-bit word of the destination, so no two
/// invocations ever write the same word — a pixel group is five bytes and
/// straddles words, which is why the split is by word and not by group.
/// A word covers bytes of at most two groups; each is built once.
const PACK_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read_write> dst: array<u32>;
@group(0) @binding(1) var plane_y: texture_2d<f32>;
@group(0) @binding(2) var plane_cb: texture_2d<f32>;
@group(0) @binding(3) var plane_cr: texture_2d<f32>;

// `unpack_planar`'s `code_of`: a 16-bit sample read as its two bytes
// (Rg8Unorm), its top ten bits the code — `st2110_core::planar::sample_to_code`.
fn code_of(t: texture_2d<f32>, p: vec2<u32>) -> u32 {
    let v = textureLoad(t, p, 0);
    let sample = u32(round(v.r * 255.0)) | (u32(round(v.g * 255.0)) << 8u);
    return sample >> 6u;
}

// Must match PACK_WORDS_PER_ROW on the Rust side.
const WORDS_PER_ROW: u32 = 16384u;

@compute @workgroup_size(64)
fn pack_planar(@builtin(global_invocation_id) gid: vec3<u32>) {
    let word = gid.y * WORDS_PER_ROW + gid.x;
    if word >= arrayLength(&dst) {
        return;
    }
    let size = textureDimensions(plane_y);
    let chroma = textureDimensions(plane_cb);
    let groups = size.x / 2u;
    let row_bytes = groups * 5u;
    let total = row_bytes * size.y;
    var out = 0u;
    var built = 0xFFFFFFFFu;
    var pg = array<u32, 5>(0u, 0u, 0u, 0u, 0u);
    for (var k = 0u; k < 4u; k = k + 1u) {
        let i = word * 4u + k;
        if i >= total {
            break;
        }
        let row = i / row_bytes;
        let off = i % row_bytes;
        let g = off / 5u;
        let key = row * groups + g;
        if key != built {
            built = key;
            let x = g * 2u;
            // The chroma site of the group's first pixel: its own sample in
            // 4:2:2, the even column in 4:4:4 (`down_chroma_444_to_422`).
            let c = vec2<u32>(x * chroma.x / size.x, row * chroma.y / size.y);
            let cb = code_of(plane_cb, c);
            let y0 = code_of(plane_y, vec2<u32>(x, row));
            let cr = code_of(plane_cr, c);
            let y1 = code_of(plane_y, vec2<u32>(x + 1u, row));
            // `st2110_core::pgroup::pack_one`.
            pg[0] = cb >> 2u;
            pg[1] = ((cb & 3u) << 6u) | (y0 >> 4u);
            pg[2] = ((y0 & 15u) << 4u) | (cr >> 6u);
            pg[3] = ((cr & 63u) << 2u) | (y1 >> 8u);
            pg[4] = y1 & 255u;
        }
        out = out | (pg[off % 5u] << (k * 8u));
    }
    dst[word] = out;
}
"#;

/// Must match `@workgroup_size(64)` in [`PACK_WGSL`].
const PACK_WORKGROUP: u32 = 64;

/// Words one row of the pack dispatch covers: a 4K frame is ~5.2 M words,
/// far past the 65 535 workgroups one dimension may have, so the dispatch
/// is two-dimensional. Must match `WORDS_PER_ROW` in [`PACK_WGSL`].
const PACK_WORDS_PER_ROW: u32 = 16384;

/// The pipelines, one set per window.
pub(crate) struct PlanarPass {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    pack: wgpu::ComputePipeline,
    pack_layout: wgpu::BindGroupLayout,
}

impl PlanarPass {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("unpack_planar"),
            source: wgpu::ShaderSource::Wgsl(UNPACK_WGSL.into()),
        });
        let plane = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("unpack_planar bindings"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: OUTPUT_FORMAT,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
                plane(3),
                plane(4),
                plane(5),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("unpack_planar layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("unpack_planar"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some(ENTRY_POINT),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        let pack_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("pack_planar"),
            source: wgpu::ShaderSource::Wgsl(PACK_WGSL.into()),
        });
        let pack_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pack_planar bindings"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: false },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                plane(1),
                plane(2),
                plane(3),
            ],
        });
        let pack_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pack_planar layout"),
            bind_group_layouts: &[Some(&pack_layout)],
            immediate_size: 0,
        });
        let pack = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("pack_planar"),
            layout: Some(&pack_pipeline_layout),
            module: &pack_module,
            entry_point: Some("pack_planar"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        Self {
            pipeline,
            layout,
            pack,
            pack_layout,
        }
    }

    /// The pack pass's bindings: `planes` packed into `pgroups`, which is
    /// a tile's `Unpacker::source_buffer`, a test's own buffer, or (LX-11)
    /// the raw wall's.
    pub(crate) fn bind_pack(
        &self,
        device: &wgpu::Device,
        pgroups: &wgpu::Buffer,
        planes: &[wgpu::TextureView; 3],
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("pack_planar"),
            layout: &self.pack_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: pgroups.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&planes[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&planes[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&planes[2]),
                },
            ],
        })
    }

    /// Record the pack of one frame into a buffer of `bytes` bytes, timed
    /// as `stage`.
    pub(crate) fn record_pack(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bind_group: &wgpu::BindGroup,
        bytes: u64,
        timer: &GpuTimer,
        stage: Stage,
    ) {
        let words = bytes.div_ceil(4) as u32;
        let groups = words.div_ceil(PACK_WORKGROUP);
        let per_row = PACK_WORDS_PER_ROW / PACK_WORKGROUP;
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("pack_planar"),
            timestamp_writes: timer.compute(stage),
        });
        pass.set_pipeline(&self.pack);
        pass.set_bind_group(0, bind_group, &[]);
        pass.dispatch_workgroups(groups.min(per_row), groups.div_ceil(per_row), 1);
    }

    fn bind(
        &self,
        device: &wgpu::Device,
        output: &wgpu::TextureView,
        planes: &[wgpu::TextureView; 3],
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("unpack_planar"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(output),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&planes[0]),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&planes[1]),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&planes[2]),
                },
            ],
        })
    }

    fn record(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        bind_group: &wgpu::BindGroup,
        width: u32,
        height: u32,
        timer: &GpuTimer,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("unpack_planar"),
            timestamp_writes: timer.compute(Stage::Tiles),
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.dispatch_workgroups(width.div_ceil(WORKGROUP), height.div_ceil(WORKGROUP), 1);
    }
}

/// Three planes as textures this window can read, and the bind groups
/// that read them.
struct Bound {
    _textures: [wgpu::Texture; 3],
    views: [wgpu::TextureView; 3],
    bind_group: wgpu::BindGroup,
    /// The pack pass's, built the first time a re-sending window needs it.
    pack: Option<wgpu::BindGroup>,
}

impl Bound {
    fn new(
        device: &wgpu::Device,
        pass: &PlanarPass,
        unpacker: &Unpacker,
        textures: [wgpu::Texture; 3],
    ) -> Self {
        let views = textures
            .each_ref()
            .map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()));
        let bind_group = pass.bind(device, unpacker.texture_view(), &views);
        Self {
            _textures: textures,
            views,
            bind_group,
            pack: None,
        }
    }
}

/// One tile's imports.
pub(crate) struct TilePlanes {
    imported: Vec<(Identity, Bound)>,
    /// Set by the first import that failed: from then on this tile's planes
    /// go through host memory (see the module docs).
    staged: Option<(Bound, [wgpu::Texture; 3], (u32, u32))>,
    import_refused: bool,
}

impl TilePlanes {
    pub(crate) fn new() -> Self {
        Self {
            imported: Vec::new(),
            staged: None,
            import_refused: false,
        }
    }

    /// Forget every bind group: the tile's output texture was reallocated.
    pub(crate) fn invalidate(&mut self) {
        self.imported.clear();
        self.staged = None;
    }

    /// Record the conversion of `frame` into `unpacker`'s output — and,
    /// when `pack` is set (a window that re-sends), its pgroups into
    /// `unpacker`'s source buffer for the compositor.
    ///
    /// The caller submits `encoder` and then keeps `frame` alive until the
    /// GPU has finished with it — its planes go back to the decoder when it
    /// drops.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        gpu: &crate::gpu::GpuContext,
        pass: &PlanarPass,
        encoder: &mut wgpu::CommandEncoder,
        unpacker: &Unpacker,
        frame: &GpuVideoFrame,
        label: &str,
        pack: bool,
        timer: &GpuTimer,
    ) -> Result<(), String> {
        let (device, queue) = (&gpu.device, &gpu.queue);
        let mut bound = None;
        if !self.import_refused {
            match self.imported_for(device, pass, unpacker, frame) {
                Ok(i) => bound = Some(&mut self.imported[i].1),
                Err(why) => {
                    lunalux_log::say!(
                        "viewer-dev: {label}: cannot import the decoder's GPU planes ({why}); \
                         copying them through host memory instead, which costs a readback and \
                         an upload per frame"
                    );
                    self.import_refused = true;
                    self.imported.clear();
                }
            }
        }
        let bound = match bound {
            Some(bound) => bound,
            None => self.staged_for(device, queue, pass, unpacker, frame)?,
        };
        pass.record(
            encoder,
            &bound.bind_group,
            unpacker.width(),
            unpacker.height(),
            timer,
        );
        if pack {
            let source = unpacker.source_buffer();
            let bind_group = bound
                .pack
                .get_or_insert_with(|| pass.bind_pack(device, source, &bound.views));
            pass.record_pack(encoder, bind_group, source.size(), timer, Stage::Tiles);
        }
        Ok(())
    }

    /// The index of `frame`'s planes in `imported`, importing them first if
    /// this is the first time they have come round.
    fn imported_for(
        &mut self,
        device: &wgpu::Device,
        pass: &PlanarPass,
        unpacker: &Unpacker,
        frame: &GpuVideoFrame,
    ) -> Result<usize, String> {
        let key = platform::identity(frame)?;
        if let Some(i) = self.imported.iter().position(|(k, _)| *k == key) {
            return Ok(i);
        }
        if self.imported.len() >= MAX_IMPORTS {
            self.imported.clear();
        }
        let textures = platform::import(device, frame)?;
        self.imported
            .push((key, Bound::new(device, pass, unpacker, textures)));
        Ok(self.imported.len() - 1)
    }

    fn staged_for(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &PlanarPass,
        unpacker: &Unpacker,
        frame: &GpuVideoFrame,
    ) -> Result<&mut Bound, String> {
        let geometry = frame.planes.geometry();
        let samples = geometry.plane_samples();
        let rows = geometry.plane_rows();
        let dims = (frame.width, frame.height);
        if self.staged.as_ref().is_none_or(|(_, _, d)| *d != dims) {
            let make = |i: usize| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("planar staged"),
                    size: wgpu::Extent3d {
                        width: samples[i] as u32,
                        height: rows[i],
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rg8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let textures = [make(0), make(1), make(2)];
            let copies = textures.clone();
            self.staged = Some((Bound::new(device, pass, unpacker, textures), copies, dims));
        }
        let (bound, textures, _) = self.staged.as_mut().expect("made above");
        let read = frame.planes.read_planes(|bytes, strides| {
            for i in 0..3 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &textures[i],
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    bytes[i],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(strides[i] as u32),
                        rows_per_image: Some(rows[i]),
                    },
                    wgpu::Extent3d {
                        width: samples[i] as u32,
                        height: rows[i],
                        depth_or_array_layers: 1,
                    },
                );
            }
        });
        if !read {
            return Err("the decoder's planes would not read back".to_string());
        }
        Ok(bound)
    }
}

/// What finds a frame's planes again in a tile's imports.
type Identity = (u64, u64);

/// Linux: the planes are dma-bufs, imported through Vulkan (LX-09).
#[cfg(target_os = "linux")]
mod platform {
    use std::os::fd::AsRawFd;

    use lunalux_stream::GpuVideoFrame;
    use lunalux_surface::DmaBufPlane;

    use super::Identity;

    fn planes(frame: &GpuVideoFrame) -> Result<&[DmaBufPlane; 3], String> {
        frame
            .planes
            .dmabuf_planes()
            .ok_or_else(|| "a GPU frame with no dma-buf planes".to_string())
    }

    /// The Y plane's dma-buf identity: device and inode of the descriptor.
    pub(super) fn identity(frame: &GpuVideoFrame) -> Result<Identity, String> {
        let plane = &planes(frame)?[0];
        // SAFETY: `fstat` on a live descriptor into a zeroed local of the
        // type it writes.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstat(plane.fd().as_raw_fd(), &mut st) };
        if rc != 0 {
            return Err(format!("fstat: {}", std::io::Error::last_os_error()));
        }
        Ok((st.st_dev, st.st_ino))
    }

    /// The frame's three planes as textures of this device.
    pub(super) fn import(
        device: &wgpu::Device,
        frame: &GpuVideoFrame,
    ) -> Result<[wgpu::Texture; 3], String> {
        let planes = planes(frame)?;
        Ok([
            import_one(device, &planes[0], "planar Y")?,
            import_one(device, &planes[1], "planar Cb")?,
            import_one(device, &planes[2], "planar Cr")?,
        ])
    }

    /// One plane as a texture of this device, over the same memory.
    fn import_one(
        device: &wgpu::Device,
        plane: &DmaBufPlane,
        label: &str,
    ) -> Result<wgpu::Texture, String> {
        let desc = plane.desc();
        let format = match desc.bytes_per_element {
            2 => wgpu::TextureFormat::Rg8Unorm,
            1 => wgpu::TextureFormat::R8Unorm,
            n => return Err(format!("a {n}-byte sample")),
        };
        let size = wgpu::Extent3d {
            width: desc.width as u32,
            height: desc.height as u32,
            depth_or_array_layers: 1,
        };
        // A duplicate, because the import consumes the descriptor it is given
        // and the frame's own belongs to the session's pool.
        let fd = plane
            .fd()
            .try_clone_to_owned()
            .map_err(|e| format!("duplicating the dma-buf: {e}"))?;
        let hal_desc = wgpu::hal::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::wgt::TextureUses::RESOURCE,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
        };
        let hal_texture = {
            // SAFETY: `as_hal` lends the backend device for the guard's life,
            // and the import below happens inside it.
            let hal_device = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }
                .ok_or("this window's GPU device is not Vulkan")?;
            // SAFETY: `fd` is a live dma-buf of exactly this layout — the
            // modifier, pitch and offset are the allocator's own answers — and
            // the device was created with VULKAN_EXTERNAL_MEMORY_DMA_BUF when
            // the adapter offered it (the call refuses by name when not).
            unsafe {
                hal_device.texture_from_dmabuf_fd(
                    fd,
                    &hal_desc,
                    plane.modifier(),
                    plane.pitch(),
                    plane.offset(),
                )
            }
            .map_err(|e| format!("the driver refused the import: {e}"))?
        };
        let descriptor = wgpu::TextureDescriptor {
            label: Some(label),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        // SAFETY: the hal texture was created on this device from the
        // descriptor above. Its contents are the decoder's, written before the
        // frame was handed over (`decode_finish` waits for its own GPU work),
        // so it is initialized; UNINITIALIZED here only means wgpu starts its
        // layout tracking from UNDEFINED, which on a LINEAR image moves no
        // bytes.
        Ok(unsafe {
            device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                hal_texture,
                &descriptor,
                wgpu::wgt::TextureUses::UNINITIALIZED,
            )
        })
    }
}

/// macOS: the planes are `IOSurface`s, imported through Metal with the join
/// the re-send compositor already makes (`interop`, V-06).
#[cfg(target_os = "macos")]
mod platform {
    use lunalux_stream::GpuVideoFrame;

    use super::Identity;

    fn handles(frame: &GpuVideoFrame) -> Result<[*mut std::ffi::c_void; 3], String> {
        frame
            .planes
            .surface_handles()
            .ok_or_else(|| "a GPU frame with no IOSurface planes".to_string())
    }

    /// The Y and Cb planes' `IOSurfaceRef`s. An address is a sound key here
    /// for the reason an inode is on Linux: the imported Metal texture
    /// retains its surface, so while an import is cached no other surface
    /// can be allocated at that address.
    pub(super) fn identity(frame: &GpuVideoFrame) -> Result<Identity, String> {
        let handles = handles(frame)?;
        Ok((handles[0] as usize as u64, handles[1] as usize as u64))
    }

    /// The frame's three planes as textures of this device.
    pub(super) fn import(
        device: &wgpu::Device,
        frame: &GpuVideoFrame,
    ) -> Result<[wgpu::Texture; 3], String> {
        let handles = handles(frame)?;
        let geometry = frame.planes.geometry();
        let (samples, rows) = (geometry.plane_samples(), geometry.plane_rows());
        let one = |i: usize, name: &'static str| {
            // SAFETY: the handles are the live surfaces of a frame the
            // caller holds for this call, allocated by the session for
            // exactly this geometry at two bytes per sample (L016); the
            // texture retains its surface, so it may outlive the frame.
            unsafe {
                crate::interop::import_decoded_plane(
                    device,
                    handles[i],
                    name,
                    samples[i] as u32,
                    rows[i],
                )
            }
            .map_err(|e| e.to_string())
        };
        Ok([one(0, "Y")?, one(1, "Cb")?, one(2, "Cr")?])
    }
}

/// The import and the pack against the CPU converters the packed path is
/// built from, over real GPU-resident planes (`IOSurface`s on macOS,
/// dma-bufs on Linux) the way a session allocates them — no codec plugin
/// in the loop, so what is compared is exactly this module.
#[cfg(test)]
mod tests {
    use lunalux_stream::{FrameIntegrity, PlanarFramePool};
    use lunalux_timebase::MediaTime;
    use st2110_core::format::{Colorimetry, VideoFormat};
    use st2110_core::planar::{self, PlanarChroma, PlanarPlane, PlanarPlaneMut};

    use super::*;
    use crate::gpu::{wait_for_gpu, GpuContext};

    /// A GPU, or a loud skip (`shader_cpu_parity`'s rule).
    fn gpu(what: &str) -> Option<GpuContext> {
        match GpuContext::headless() {
            Ok(gpu) => Some(gpu),
            Err(e) => {
                eprintln!("SKIPPED {what}: no GPU adapter here ({e})");
                None
            }
        }
    }

    /// A frame of `pool`'s, filled with 16-bit samples that sweep the code
    /// space and carry low bits the `>> 6` must drop.
    fn frame(pool: &PlanarFramePool, width: u32, height: u32) -> GpuVideoFrame {
        let mut planes = pool.acquire().expect("a fresh pool has a frame");
        let geometry = planes.geometry();
        let samples = geometry.plane_samples();
        let rows = geometry.plane_rows();
        planes.write_planes(|bytes, strides| {
            for p in 0..3 {
                for row in 0..rows[p] as usize {
                    for x in 0..samples[p] {
                        let v = (x * 2654 + row * 40503 + p * 7919) as u32;
                        let sample = (v.wrapping_mul(2_654_435_761) >> 16) as u16;
                        let at = row * strides[p] + x * 2;
                        bytes[p][at..at + 2].copy_from_slice(&sample.to_le_bytes());
                    }
                }
            }
        });
        GpuVideoFrame {
            planes,
            format: VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            width,
            height,
            rtp_time: 0,
            arrival: MediaTime(0),
            integrity: FrameIntegrity::Complete,
            index: 0,
        }
    }

    /// What the session's packed path makes of the same planes: the even
    /// chroma columns of a 4:4:4 frame, then `pack_from_planar`.
    fn cpu_pgroups(frame: &GpuVideoFrame) -> Vec<u8> {
        let (width, height) = (frame.width, frame.height);
        let geometry = frame.planes.geometry();
        let narrow = planar::PlanarGeometry::new(width, height, PlanarChroma::Yuv422).unwrap();
        let mut packed = vec![0u8; narrow.packed_bytes()];
        let read = frame.planes.read_planes(|bytes, strides| {
            let plane = |i: usize| PlanarPlane {
                data: bytes[i],
                stride: strides[i],
            };
            if geometry.plane_samples()[1] == width as usize {
                let stride = narrow.plane_strides()[1];
                let mut down = [0, 1].map(|_| vec![0u8; narrow.plane_bytes()[1]]);
                for (i, dst) in down.iter_mut().enumerate() {
                    planar::down_chroma_444_to_422(
                        &plane(i + 1),
                        &mut PlanarPlaneMut { data: dst, stride },
                        width,
                        height,
                    )
                    .unwrap();
                }
                let planes = [
                    plane(0),
                    PlanarPlane {
                        data: &down[0],
                        stride,
                    },
                    PlanarPlane {
                        data: &down[1],
                        stride,
                    },
                ];
                planar::pack_from_planar(&planes, width, height, &mut packed).unwrap();
            } else {
                let planes = [plane(0), plane(1), plane(2)];
                planar::pack_from_planar(&planes, width, height, &mut packed).unwrap();
            }
        });
        assert!(read, "the test's own planes would not read back");
        packed
    }

    /// The GPU pack of `bound`'s planes, read back.
    fn gpu_pgroups(gpu: &GpuContext, pass: &PlanarPass, bound: &Bound, bytes: usize) -> Vec<u8> {
        let size = bytes.next_multiple_of(4) as u64;
        let buffer = |usage| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test pgroups"),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let packed = buffer(wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC);
        let readback = buffer(wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST);
        let bind_group = pass.bind_pack(&gpu.device, &packed, &bound.views);
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        pass.record_pack(
            &mut encoder,
            &bind_group,
            size,
            &GpuTimer::disabled(),
            Stage::Tiles,
        );
        encoder.copy_buffer_to_buffer(&packed, 0, &readback, 0, size);
        gpu.queue.submit([encoder.finish()]);
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, |r| r.unwrap());
        wait_for_gpu(&gpu.device);
        let out = readback
            .slice(..)
            .get_mapped_range()
            .expect("mapped")
            .to_vec();
        out[..bytes].to_vec()
    }

    /// The window's picture of `frame` through `planes` (and, with `pack`,
    /// its pgroups in the unpacker's source buffer).
    fn record(
        gpu: &GpuContext,
        pass: &PlanarPass,
        planes: &mut TilePlanes,
        unpacker: &Unpacker,
        frame: &GpuVideoFrame,
        pack: bool,
    ) {
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        planes
            .record(
                gpu,
                pass,
                &mut encoder,
                unpacker,
                frame,
                "test",
                pack,
                &GpuTimer::disabled(),
            )
            .expect("recorded");
        gpu.queue.submit([encoder.finish()]);
        wait_for_gpu(&gpu.device);
    }

    fn check(chroma: PlanarChroma, width: u32, height: u32) {
        let what = format!("{chroma:?} {width}x{height}");
        let Some(gpu) = gpu(&what) else { return };
        let pool = match PlanarFramePool::gpu_resident(width, height, chroma, 2) {
            Ok(pool) => pool,
            Err(e) => {
                eprintln!("SKIPPED {what}: no GPU-resident planes here ({e})");
                return;
            }
        };
        let frame = frame(&pool, width, height);
        let pass = PlanarPass::new(&gpu.device);
        let expected = cpu_pgroups(&frame);

        // The CPU packed path's picture.
        let mut packed = Unpacker::new(&gpu.device, width, height).unwrap();
        packed.run(&gpu.device, &gpu.queue, &expected).unwrap();
        let packed_rgba = packed.read_rgba(&gpu.device, &gpu.queue);

        // The import, not the fallback.
        let mut planes = TilePlanes::new();
        let unpacker = Unpacker::new(&gpu.device, width, height).unwrap();
        record(&gpu, &pass, &mut planes, &unpacker, &frame, true);
        assert!(
            !planes.import_refused && planes.imported.len() == 1,
            "{what}: the planes were not imported"
        );
        let planar_rgba = unpacker.read_rgba(&gpu.device, &gpu.queue);
        // Again: found in the cache rather than imported twice.
        record(&gpu, &pass, &mut planes, &unpacker, &frame, false);
        assert_eq!(planes.imported.len(), 1, "{what}: imported twice");

        // The pack, byte for byte against `pack_from_planar`.
        let got = gpu_pgroups(&gpu, &pass, &planes.imported[0].1, expected.len());
        if let Some(i) = got.iter().zip(&expected).position(|(a, b)| a != b) {
            panic!(
                "{what}: pgroup byte {i} (row {}, group {}) is {:#04x}, the CPU packs {:#04x}",
                i / (width as usize / 2 * 5),
                i % (width as usize / 2 * 5) / 5,
                got[i],
                expected[i]
            );
        }
        // And what `record` packed into the source buffer is what the
        // compositor and the packed unpack read: the CPU path's picture.
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        unpacker.dispatch(&mut encoder);
        gpu.queue.submit([encoder.finish()]);
        let repacked_rgba = unpacker.read_rgba(&gpu.device, &gpu.queue);
        assert!(
            repacked_rgba == packed_rgba,
            "{what}: the source buffer's pgroups differ"
        );

        // 4:2:2 planes carry exactly what the pgroups do, so the planar
        // picture is the packed one to the byte; 4:4:4 shows its full
        // chroma, which is the point of taking planes.
        if chroma == PlanarChroma::Yuv422 {
            assert!(
                planar_rgba == packed_rgba,
                "{what}: planar picture differs from packed"
            );
        } else {
            assert!(
                planar_rgba != packed_rgba,
                "{what}: 4:4:4 chroma was not read at full width"
            );
        }

        // The honest fallback draws the same picture through host memory.
        let mut staged = TilePlanes::new();
        staged.import_refused = true;
        let fallback = Unpacker::new(&gpu.device, width, height).unwrap();
        record(&gpu, &pass, &mut staged, &fallback, &frame, false);
        assert!(staged.imported.is_empty() && staged.staged.is_some());
        let staged_rgba = fallback.read_rgba(&gpu.device, &gpu.queue);
        assert!(
            staged_rgba == planar_rgba,
            "{what}: the staged picture differs"
        );
    }

    /// A row of 175 bytes: pixel groups straddle words *and* rows.
    #[test]
    fn odd_row_bytes_422() {
        check(PlanarChroma::Yuv422, 70, 9);
    }

    #[test]
    fn odd_row_bytes_444() {
        check(PlanarChroma::Yuv444, 70, 9);
    }

    /// The codec's own shape (ADR 0026: 4:4:4) at the size that matters,
    /// which also takes the pack dispatch past one row of workgroups.
    #[test]
    fn hd_444() {
        check(PlanarChroma::Yuv444, 1920, 1080);
    }
}
