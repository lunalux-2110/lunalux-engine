//! The GPU unpack pass: wire-native 4:2:2 10-bit pgroups in, RGBA8 texture
//! out, running `shaders/unpack_ycbcr422_10.wgsl`.
//!
//! One [`Unpacker`] owns everything one geometry needs — the source buffer,
//! the uniform block, the output texture and the bind group — and reuses
//! all of it frame after frame. Only a geometry change reallocates
//! ([`Unpacker::resize`]), because a 2110 stream's geometry changes at most
//! when the session is reconfigured, never per frame.
//!
//! The output texture is an ordinary sampled texture as well as a storage
//! texture, which is what lets the viewer blit it to a window and the
//! parity test copy it straight back to the CPU with nothing else in the
//! way — the same texture, the same pixels, two consumers.

use thiserror::Error;

/// The shared WGSL library (ADR 0004), compiled into every consumer rather
/// than loaded at runtime: a shader change is a rebuild, and a syntax error
/// is a build/test failure instead of a surprise on someone's machine.
pub const UNPACK_WGSL: &str = include_str!("../../../shaders/unpack_ycbcr422_10.wgsl");

/// The compute entry point in [`UNPACK_WGSL`].
const ENTRY_POINT: &str = "unpack";

/// Must match `@workgroup_size(8, 8)` in the shader.
const WORKGROUP: (u32, u32) = (8, 8);

/// The texture format the shader writes and the viewer samples: 8-bit RGBA
/// in gamma space, i.e. exactly the bytes `st2110_core::convert` produces.
/// Deliberately *not* an `*Srgb` format — these are already display-encoded
/// values, and asking the hardware to apply a transfer function to them
/// would be a second, wrong colour conversion.
pub const OUTPUT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Alignment `copy_texture_to_buffer` requires of each output row.
const COPY_ROW_ALIGNMENT: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

/// Geometry or frame data the unpack pass cannot accept. Every variant is a
/// caller mistake caught before any GPU resource is touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum UnpackError {
    #[error("width {width} must be even and non-zero: 4:2:2 carries two pixels per pixel group")]
    InvalidWidth { width: u32 },
    #[error("height {height} must be non-zero")]
    InvalidHeight { height: u32 },
    #[error("{width}x{height} exceeds this GPU's maximum 2D texture dimension of {max}")]
    TooLargeForGpu { width: u32, height: u32, max: u32 },
    #[error("frame is {got} bytes, but {width}x{height} of 4:2:2 10-bit is {want}")]
    WrongFrameLength {
        width: u32,
        height: u32,
        want: usize,
        got: usize,
    },
}

/// Everything the unpack pass needs for one geometry.
pub struct Unpacker {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    width: u32,
    height: u32,
    /// `height * row_bytes`, the exact length of a frame this unpacker takes.
    frame_bytes: usize,
    uniform: wgpu::Buffer,
    source: wgpu::Buffer,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    /// Only allocated when a frame's length is not a multiple of 4, which
    /// `write_buffer` requires; at broadcast geometries it never is.
    padding: Vec<u8>,
}

impl Unpacker {
    /// Compile the shader and allocate for `width` x `height`.
    pub fn new(device: &wgpu::Device, width: u32, height: u32) -> Result<Self, UnpackError> {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("unpack_ycbcr422_10"),
            source: wgpu::ShaderSource::Wgsl(UNPACK_WGSL.into()),
        });

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("unpack_ycbcr422_10 bindings"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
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
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("unpack_ycbcr422_10 layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("unpack_ycbcr422_10"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some(ENTRY_POINT),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        let (uniform, source, texture, view, bind_group, frame_bytes) =
            allocate(device, &layout, width, height)?;

        Ok(Self {
            pipeline,
            layout,
            width,
            height,
            frame_bytes,
            uniform,
            source,
            texture,
            view,
            bind_group,
            padding: Vec::new(),
        })
    }

    /// Reallocate for a new geometry, keeping the compiled pipeline. A
    /// no-op when the geometry is unchanged, so callers can hand it every
    /// frame's dimensions without thinking about it.
    pub fn resize(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> Result<(), UnpackError> {
        if (width, height) == (self.width, self.height) {
            return Ok(());
        }
        let (uniform, source, texture, view, bind_group, frame_bytes) =
            allocate(device, &self.layout, width, height)?;
        self.width = width;
        self.height = height;
        self.frame_bytes = frame_bytes;
        self.uniform = uniform;
        self.source = source;
        self.texture = texture;
        self.view = view;
        self.bind_group = bind_group;
        self.padding.clear();
        Ok(())
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Exact length in bytes of a frame this unpacker accepts.
    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// The unpacked RGBA8 texture. Valid once a dispatch recorded by
    /// [`Unpacker::dispatch`] has been submitted.
    pub fn texture_view(&self) -> &wgpu::TextureView {
        &self.view
    }

    pub fn texture(&self) -> &wgpu::Texture {
        &self.texture
    }

    /// The frame's wire bytes as they sit on the GPU — what
    /// [`Unpacker::upload`] last wrote.
    ///
    /// Exposed for MV-02's wall compositor, which reads the *source* rather
    /// than this unpacker's RGBA8 output: composing from the display
    /// texture would put an 8-bit RGB round trip in the middle of a path
    /// whose whole claim is that it carries 10 bits end to end. Two
    /// consumers of one upload, which is also why the re-send costs no
    /// second copy to the GPU.
    ///
    /// The buffer is replaced by [`Unpacker::resize`], so a bind group
    /// built over it has to be rebuilt when the geometry changes.
    pub fn source_buffer(&self) -> &wgpu::Buffer {
        &self.source
    }

    /// Pixel groups per row — `width / 2`, which the compose shader needs
    /// to find a row in [`Unpacker::source_buffer`].
    pub fn pgroups_per_row(&self) -> u32 {
        self.width / 2
    }

    /// Copy one frame's wire bytes to the GPU.
    ///
    /// `frame` is handed over verbatim — no repacking, no reinterpretation
    /// on this side. The shader does the unpacking, which is the whole
    /// point: the CPU's job on the display path is a memcpy.
    pub fn upload(&mut self, queue: &wgpu::Queue, frame: &[u8]) -> Result<(), UnpackError> {
        if frame.len() != self.frame_bytes {
            return Err(UnpackError::WrongFrameLength {
                width: self.width,
                height: self.height,
                want: self.frame_bytes,
                got: frame.len(),
            });
        }
        if frame.len().is_multiple_of(4) {
            queue.write_buffer(&self.source, 0, frame);
        } else {
            // `write_buffer` copies whole 4-byte words. Odd geometries can
            // land on a frame length that is not a multiple of 4 (e.g. a
            // 66x2 frame is 330 bytes), so those get a padded copy; the
            // tail bytes are never read, since no pixel group starts there.
            let padded = frame.len().next_multiple_of(4);
            self.padding.resize(padded, 0);
            self.padding[..frame.len()].copy_from_slice(frame);
            queue.write_buffer(&self.source, 0, &self.padding);
        }
        Ok(())
    }

    /// Record the compute pass that unpacks the uploaded frame into the
    /// output texture.
    pub fn dispatch(&self, encoder: &mut wgpu::CommandEncoder) {
        self.dispatch_timed(encoder, None);
    }

    /// [`Self::dispatch`], with the pass's GPU timestamps (MV-19).
    pub(crate) fn dispatch_timed(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        timestamp_writes: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) {
        let pgroups_per_row = self.width / 2;
        let groups_x = pgroups_per_row.div_ceil(WORKGROUP.0);
        let groups_y = self.height.div_ceil(WORKGROUP.1);

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("unpack_ycbcr422_10"),
            timestamp_writes,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bind_group, &[]);
        pass.dispatch_workgroups(groups_x, groups_y, 1);
    }

    /// Upload, dispatch, submit: the whole pass for one frame, for callers
    /// that have nothing else to put in the same command buffer.
    pub fn run(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &[u8],
    ) -> Result<(), UnpackError> {
        self.upload(queue, frame)?;
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("unpack_ycbcr422_10"),
        });
        self.dispatch(&mut encoder);
        queue.submit([encoder.finish()]);
        Ok(())
    }

    /// Read the unpacked texture back to the CPU as tightly packed RGBA8
    /// (`width * height * 4` bytes), blocking until the GPU is done.
    ///
    /// This is the parity test's half of the CPU↔GPU comparison, not
    /// something the display path does: a per-frame readback would stall
    /// the pipeline for nothing.
    pub fn read_rgba(&self, device: &wgpu::Device, queue: &wgpu::Queue) -> Vec<u8> {
        let tight_row = self.width as usize * 4;
        let padded_row = (self.width * 4).next_multiple_of(COPY_ROW_ALIGNMENT) as usize;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("unpack readback"),
            size: (padded_row * self.height as usize) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("unpack readback"),
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row as u32),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);

        readback.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        crate::gpu::wait_for_gpu(device);

        let mapped = readback
            .slice(..)
            .get_mapped_range()
            .expect("the readback buffer was just mapped");
        let mut out = Vec::with_capacity(tight_row * self.height as usize);
        for row in 0..self.height as usize {
            out.extend_from_slice(&mapped[row * padded_row..row * padded_row + tight_row]);
        }
        drop(mapped);
        readback.unmap();
        out
    }
}

/// Everything that depends on geometry, allocated together so the bind
/// group can never point at a buffer sized for a different frame.
#[allow(clippy::type_complexity)]
fn allocate(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    width: u32,
    height: u32,
) -> Result<
    (
        wgpu::Buffer,
        wgpu::Buffer,
        wgpu::Texture,
        wgpu::TextureView,
        wgpu::BindGroup,
        usize,
    ),
    UnpackError,
> {
    if width == 0 || !width.is_multiple_of(2) {
        return Err(UnpackError::InvalidWidth { width });
    }
    if height == 0 {
        return Err(UnpackError::InvalidHeight { height });
    }
    let max = device.limits().max_texture_dimension_2d;
    if width > max || height > max {
        return Err(UnpackError::TooLargeForGpu { width, height, max });
    }

    let pgroups_per_row = width / 2;
    let row_bytes = pgroups_per_row as usize * st2110_core::pgroup::PGROUP_BYTES;
    let frame_bytes = row_bytes * height as usize;

    // Uniform blocks are 16-byte aligned; this one is exactly one block.
    let geometry: [u32; 4] = [width, height, pgroups_per_row, 0];
    let mut geometry_bytes = [0u8; 16];
    for (i, value) in geometry.iter().enumerate() {
        geometry_bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_ne_bytes());
    }
    let uniform = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("unpack geometry"),
        size: geometry_bytes.len() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: true,
    });
    uniform
        .slice(..)
        .get_mapped_range_mut()
        .expect("the uniform buffer was created mapped")
        .copy_from_slice(&geometry_bytes);
    uniform.unmap();

    // The shader reads this as `array<u32>`, so its length is rounded up to
    // a whole word; the padding bytes belong to no pixel group.
    let source = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("unpack source pgroups"),
        size: frame_bytes.next_multiple_of(4) as u64,
        // COPY_SRC: a difference tile keeps copies of the frames it
        // subtracts (MV-12).
        usage: wgpu::BufferUsages::STORAGE
            | wgpu::BufferUsages::COPY_DST
            | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });

    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("unpacked rgba8"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OUTPUT_FORMAT,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("unpack bindings"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: source.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&view),
            },
        ],
    });

    Ok((uniform, source, texture, view, bind_group, frame_bytes))
}
