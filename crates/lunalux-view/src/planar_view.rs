//! A compressed stream's decoded planes, on screen with nothing copied
//! (LX-09, Linux).
//!
//! The packed path a compressed stream took before this module existed was,
//! on a discrete GPU: decode on the GPU → read 16-bit 4:4:4 planes back
//! across PCIe → downsample chroma and pack pgroups on the CPU → upload the
//! pgroups → unpack on the GPU. On the-brain that round trip cost more than
//! a 1080p60 frame interval and the receive queue overflowed behind it.
//!
//! Here the decoder writes dma-bufs the session allocated
//! ([`lunalux_stream::GpuVideoFrame`]), and this module imports those same
//! buffers into the window's own `wgpu` device and converts them to the
//! tile's RGBA texture in one compute pass — the `unpack_planar` entry of
//! the shader the packed path uses, so the colour conversion is literally
//! the same function:
//!
//! ```text
//!   dma-buf ──texture_from_dmabuf_fd──▶ hal texture ──create_texture_from_hal──▶ wgpu::Texture
//!   3 planes ──unpack_planar──▶ the tile's RGBA texture ──▶ blit, exactly as before
//! ```
//!
//! # Imports are cached per buffer
//!
//! A frame's planes come out of a small fixed pool, so the same few buffers
//! come round again and again. Importing one is a `vkCreateImage` plus a
//! `vkAllocateMemory` (C-11 priced it at about a millisecond per frame of
//! three planes), so each buffer is imported once and found again by the
//! dma-buf's inode — the key C-11 chose, and for the same reason: an fd
//! number can be reused, an inode cannot while the buffer lives, and the
//! import holds its own duplicate descriptor that keeps it alive.
//!
//! # When the import is not available
//!
//! A window whose device is not Vulkan, or whose driver will not import a
//! dma-buf, still shows the picture: the planes are read back through the
//! diagnostic door and written into textures of this module's own. That is
//! the staging copy the module exists to avoid, so it is said once, by name,
//! and never silently taken.

use std::os::fd::AsRawFd;

use lunalux_stream::GpuVideoFrame;
use lunalux_surface::DmaBufPlane;

use crate::unpack::{Unpacker, OUTPUT_FORMAT, UNPACK_WGSL};

/// The compute entry point in [`UNPACK_WGSL`] this module runs.
const ENTRY_POINT: &str = "unpack_planar";

/// Must match `@workgroup_size(8, 8)` in the shader.
const WORKGROUP: u32 = 8;

/// A new session's pool arrives with new buffers; once a tile has cached
/// this many, it forgets them all rather than grow without bound.
const MAX_IMPORTS: usize = 32;

/// The pipeline, one per window.
pub(crate) struct PlanarPass {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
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
        Self { pipeline, layout }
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
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("unpack_planar"),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.dispatch_workgroups(width.div_ceil(WORKGROUP), height.div_ceil(WORKGROUP), 1);
    }
}

/// Three planes as textures this window can read, and the bind group that
/// writes them into the tile's output.
struct Bound {
    _textures: [wgpu::Texture; 3],
    bind_group: wgpu::BindGroup,
}

/// One tile's imports.
pub(crate) struct TilePlanes {
    imported: Vec<((u64, u64), Bound)>,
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

    /// Record the conversion of `frame` into `unpacker`'s output.
    ///
    /// The caller submits `encoder` and then keeps `frame` alive until the
    /// GPU has finished with it — its planes go back to the decoder when it
    /// drops.
    pub(crate) fn record(
        &mut self,
        gpu: &crate::gpu::GpuContext,
        pass: &PlanarPass,
        encoder: &mut wgpu::CommandEncoder,
        unpacker: &Unpacker,
        frame: &GpuVideoFrame,
        label: &str,
    ) -> Result<(), String> {
        let (device, queue) = (&gpu.device, &gpu.queue);
        let Some(planes) = frame.planes.dmabuf_planes() else {
            return Err("a GPU frame with no dma-buf planes".to_string());
        };
        if !self.import_refused {
            match self.imported_for(device, pass, unpacker, planes) {
                Ok(bind_group) => {
                    pass.record(encoder, bind_group, unpacker.width(), unpacker.height());
                    return Ok(());
                }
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
        let bind_group = self.staged_for(device, queue, pass, unpacker, frame)?;
        pass.record(encoder, bind_group, unpacker.width(), unpacker.height());
        Ok(())
    }

    fn imported_for(
        &mut self,
        device: &wgpu::Device,
        pass: &PlanarPass,
        unpacker: &Unpacker,
        planes: &[DmaBufPlane; 3],
    ) -> Result<&wgpu::BindGroup, String> {
        let key = identity(&planes[0])?;
        if let Some(i) = self.imported.iter().position(|(k, _)| *k == key) {
            return Ok(&self.imported[i].1.bind_group);
        }
        if self.imported.len() >= MAX_IMPORTS {
            self.imported.clear();
        }
        let textures = [
            import(device, &planes[0], "planar Y")?,
            import(device, &planes[1], "planar Cb")?,
            import(device, &planes[2], "planar Cr")?,
        ];
        let views = textures
            .each_ref()
            .map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()));
        let bind_group = pass.bind(device, unpacker.texture_view(), &views);
        self.imported.push((
            key,
            Bound {
                _textures: textures,
                bind_group,
            },
        ));
        Ok(&self.imported.last().expect("just pushed").1.bind_group)
    }

    fn staged_for(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pass: &PlanarPass,
        unpacker: &Unpacker,
        frame: &GpuVideoFrame,
    ) -> Result<&wgpu::BindGroup, String> {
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
            let views = textures
                .each_ref()
                .map(|t| t.create_view(&wgpu::TextureViewDescriptor::default()));
            let bind_group = pass.bind(device, unpacker.texture_view(), &views);
            let copies = textures.clone();
            self.staged = Some((
                Bound {
                    _textures: textures,
                    bind_group,
                },
                copies,
                dims,
            ));
        }
        let (bound, textures, _) = self.staged.as_ref().expect("made above");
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
        Ok(&bound.bind_group)
    }
}

/// The dma-buf's identity: device and inode of the descriptor.
fn identity(plane: &DmaBufPlane) -> Result<(u64, u64), String> {
    // SAFETY: `fstat` on a live descriptor into a zeroed local of the type
    // it writes.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(plane.fd().as_raw_fd(), &mut st) };
    if rc != 0 {
        return Err(format!("fstat: {}", std::io::Error::last_os_error()));
    }
    Ok((st.st_dev, st.st_ino))
}

/// One plane as a texture of this device, over the same memory.
fn import(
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
