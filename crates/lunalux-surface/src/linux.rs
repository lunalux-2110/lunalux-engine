//! Linux: a planar frame as three dma-bufs (LX-09).
//!
//! The same job [`crate::PlanarSurfaces`] does on Darwin, one platform
//! over. An `IOSurface` is memory the whole machine's GPU stack already
//! speaks; on Linux that currency is a **dma-buf** — a file descriptor for
//! a buffer the GPU holds, which any Vulkan device (the codec plugin's, the
//! viewer's `wgpu` device) can import without a byte crossing PCIe.
//! `codec-plugin.md` Ruling 10 is the codec half of the same decision
//! (ADR 0029), and C-11 built and measured the plugin's side of it; this is
//! the engine's side — the thing that *makes* the buffers a decoder writes
//! into.
//!
//! # Why this crate owns a Vulkan device
//!
//! On Darwin the operating system allocates a surface (`IOSurfaceCreate`)
//! and nobody has to own a GPU to get one. Linux has no such call for
//! device memory: a dma-buf comes out of *some* driver, and on an NVIDIA
//! machine the only one that hands out GPU-resident buffers is the Vulkan
//! (or GBM) driver. So this module brings up one small Vulkan device per
//! process, lazily, the first time a plane is asked for, and uses it for
//! nothing but allocation and the diagnostic readback below. It never
//! renders and never decodes; the decoder and the display each import the
//! buffer into their own device.
//!
//! The loader is `dlopen`ed (`ash`'s `loaded` feature, which `wgpu-hal`
//! already enables in every Linux build of this workspace), so a machine
//! with no Vulkan driver builds, links and runs — it simply gets
//! [`SurfaceError::Unsupported`] from [`PlanarDmaBufs::new`], and its
//! caller keeps the host-plane path it had before this module existed.
//!
//! # Why LINEAR
//!
//! Every plane is allocated with the `DRM_FORMAT_MOD_LINEAR` modifier: rows
//! of `pitch` bytes, no tiling. Two importers have to agree on the layout —
//! the codec plugin, which imports a plane as an image, and the viewer's
//! `wgpu`, which imports it through `texture_from_dmabuf_fd` — and LINEAR
//! is the one layout both can describe with nothing but a pitch. The
//! A6000 on the-brain reports LINEAR `R8G8_UNORM` as storage- *and*
//! sample-capable and dma-buf importable (LX-09's capability probe), which
//! is the whole requirement. At the sizes a receive path writes (one
//! decode per frame, a sub-millisecond GPU job) the tiled layouts'
//! cache advantage is not worth a format negotiation.
//!
//! 16-bit samples are allocated as `R8G8_UNORM`: this driver exposes no
//! DRM modifiers for any 16-bit-per-component format (C-11 found it; the
//! plugin imports a 10-bit plane the same way). The bytes are the same two
//! per sample, little-endian, and the ABI names no pixel format — only a
//! pitch and a sample width.

use std::ffi::CStr;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex, OnceLock};

use ash::vk;

use crate::{SurfaceDesc, SurfaceError};

/// `DRM_FORMAT_MOD_LINEAR`.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// The process's one allocation device.
struct Exporter {
    // Held for its `Drop` order only: the device goes before the instance,
    // and both before the loader library is unloaded.
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    external_fd: ash::khr::external_memory_fd::Device,
    modifiers: ash::ext::image_drm_format_modifier::Device,
    /// The queue and a command pool, for the diagnostic readback only.
    /// Behind a lock because a pool is externally synchronised and a
    /// readback may come from any thread.
    transfer: Mutex<Transfer>,
    /// What this device is, for the one log line a session prints.
    name: String,
}

struct Transfer {
    queue: vk::Queue,
    pool: vk::CommandPool,
    family: u32,
}

impl Drop for Exporter {
    fn drop(&mut self) {
        // SAFETY: every plane holds an `Arc` of this exporter, so by the
        // time it drops nothing it created is alive; the pool was created
        // on this device and is idle once the device is.
        unsafe {
            let _ = self.device.device_wait_idle();
            let pool = self
                .transfer
                .get_mut()
                .map(|t| t.pool)
                .unwrap_or_else(|p| p.into_inner().pool);
            self.device.destroy_command_pool(pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// Device extensions the export needs, all present on every driver that
/// can take part in dma-buf sharing at all.
const DEVICE_EXTENSIONS: [&CStr; 3] = [
    ash::khr::external_memory_fd::NAME,
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
];

fn exporter() -> Result<Arc<Exporter>, SurfaceError> {
    static EXPORTER: OnceLock<Result<Arc<Exporter>, SurfaceError>> = OnceLock::new();
    EXPORTER
        .get_or_init(|| Exporter::new().map(Arc::new))
        .clone()
}

/// The name of the GPU this process allocates dma-bufs on, or why there is
/// none. Brings the device up if it is not already.
pub fn dmabuf_device_name() -> Result<String, SurfaceError> {
    exporter().map(|e| e.name.clone())
}

impl Exporter {
    fn new() -> Result<Self, SurfaceError> {
        // SAFETY: loading the Vulkan loader library; `ash` resolves the
        // entry points it needs and nothing is called before that succeeds.
        let entry = unsafe { ash::Entry::load() }.map_err(|_| SurfaceError::Unsupported)?;
        let app = vk::ApplicationInfo::default()
            .application_name(c"lunalux-surface")
            .api_version(vk::API_VERSION_1_2);
        let create = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: a valid create info with no extensions or layers.
        let instance = unsafe { entry.create_instance(&create, None) }
            .map_err(|_| SurfaceError::Unsupported)?;

        match Self::pick_and_create(&instance) {
            Ok((gpu, device, family, name)) => {
                // SAFETY: `gpu` came from this instance.
                let memory = unsafe { instance.get_physical_device_memory_properties(gpu) };
                let external_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
                let modifiers =
                    ash::ext::image_drm_format_modifier::Device::new(&instance, &device);
                // SAFETY: the family index was one this device was created
                // with, and queue 0 of it exists.
                let queue = unsafe { device.get_device_queue(family, 0) };
                let pool_info = vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
                // SAFETY: a valid create info for a live device.
                let pool = match unsafe { device.create_command_pool(&pool_info, None) } {
                    Ok(pool) => pool,
                    Err(_) => {
                        // SAFETY: nothing else was created on either.
                        unsafe {
                            device.destroy_device(None);
                            instance.destroy_instance(None);
                        }
                        return Err(SurfaceError::Unsupported);
                    }
                };
                Ok(Self {
                    _entry: entry,
                    instance,
                    device,
                    memory,
                    external_fd,
                    modifiers,
                    transfer: Mutex::new(Transfer {
                        queue,
                        pool,
                        family,
                    }),
                    name,
                })
            }
            Err(e) => {
                // SAFETY: nothing was created on the instance.
                unsafe { instance.destroy_instance(None) };
                Err(e)
            }
        }
    }

    /// The GPU the codec plugin will also pick: the first discrete one,
    /// else the first integrated one, never a CPU implementation (a
    /// dma-buf from `llvmpipe` is host memory the decoder's GPU cannot
    /// import — the multi-device trap C-11 named).
    fn pick_and_create(
        instance: &ash::Instance,
    ) -> Result<(vk::PhysicalDevice, ash::Device, u32, String), SurfaceError> {
        // SAFETY: enumerating on a live instance.
        let gpus = unsafe { instance.enumerate_physical_devices() }
            .map_err(|_| SurfaceError::Unsupported)?;
        let rank = |t: vk::PhysicalDeviceType| match t {
            vk::PhysicalDeviceType::DISCRETE_GPU => Some(0),
            vk::PhysicalDeviceType::INTEGRATED_GPU => Some(1),
            _ => None,
        };
        let mut candidates: Vec<(u8, vk::PhysicalDevice)> = gpus
            .into_iter()
            .filter_map(|gpu| {
                // SAFETY: `gpu` came from this instance.
                let props = unsafe { instance.get_physical_device_properties(gpu) };
                rank(props.device_type).map(|r| (r, gpu))
            })
            .collect();
        candidates.sort_by_key(|(r, _)| *r);

        for (_, gpu) in candidates {
            // SAFETY: `gpu` came from this instance.
            let available =
                unsafe { instance.enumerate_device_extension_properties(gpu) }.unwrap_or_default();
            let has = |want: &CStr| {
                available
                    .iter()
                    .any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == want))
            };
            if !DEVICE_EXTENSIONS.iter().all(|e| has(e)) {
                continue;
            }
            // SAFETY: as above.
            let families = unsafe { instance.get_physical_device_queue_family_properties(gpu) };
            // Any queue can copy; graphics and compute queues imply transfer.
            let Some(family) = families.iter().position(|f| {
                f.queue_flags.intersects(
                    vk::QueueFlags::TRANSFER | vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE,
                )
            }) else {
                continue;
            };
            let priorities = [1.0f32];
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family as u32)
                .queue_priorities(&priorities)];
            let names: Vec<*const std::ffi::c_char> =
                DEVICE_EXTENSIONS.iter().map(|e| e.as_ptr()).collect();
            let info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queues)
                .enabled_extension_names(&names);
            // SAFETY: extensions checked present, one queue of an existing
            // family, a live physical device.
            let Ok(device) = (unsafe { instance.create_device(gpu, &info, None) }) else {
                continue;
            };
            // SAFETY: as above.
            let props = unsafe { instance.get_physical_device_properties(gpu) };
            let name = props
                .device_name_as_c_str()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "an unnamed GPU".to_string());
            return Ok((gpu, device, family as u32, name));
        }
        Err(SurfaceError::Unsupported)
    }

    fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.memory.memory_type_count).find(|&i| {
            bits & (1 << i) != 0
                && self.memory.memory_types[i as usize]
                    .property_flags
                    .contains(want)
        })
    }
}

/// One plane of a planar frame, as a dma-buf on the GPU.
pub struct DmaBufPlane {
    exporter: Arc<Exporter>,
    image: vk::Image,
    memory: vk::DeviceMemory,
    fd: OwnedFd,
    desc: SurfaceDesc,
    pitch: u64,
    offset: u64,
}

impl std::fmt::Debug for DmaBufPlane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmaBufPlane")
            .field("width", &self.desc.width)
            .field("height", &self.desc.height)
            .field("bytes_per_element", &self.desc.bytes_per_element)
            .field("pitch", &self.pitch)
            .finish()
    }
}

// SAFETY: every Vulkan handle here is used only through `&self` methods
// that are externally synchronised by the exporter's lock (the readback)
// or are immutable after creation; the fd is an owned descriptor.
unsafe impl Send for DmaBufPlane {}
// SAFETY: as above — no method mutates shared state without the lock.
unsafe impl Sync for DmaBufPlane {}

impl DmaBufPlane {
    /// Allocate one plane: `desc.width` samples of `desc.bytes_per_element`
    /// bytes (1 or 2), `desc.height` rows.
    pub fn new(desc: SurfaceDesc) -> Result<Self, SurfaceError> {
        if desc.bytes() == 0 {
            return Err(SurfaceError::Empty);
        }
        let format = match desc.bytes_per_element {
            1 => vk::Format::R8_UNORM,
            2 => vk::Format::R8G8_UNORM,
            _ => return Err(SurfaceError::Unsupported),
        };
        let exporter = exporter()?;
        let dev = &exporter.device;

        let modifiers = [DRM_FORMAT_MOD_LINEAR];
        let mut modifier_list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
        let mut external = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let create = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width: desc.width as u32,
                height: desc.height as u32,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(
                vk::ImageUsageFlags::STORAGE
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut external)
            .push_next(&mut modifier_list);
        let bytes = desc.bytes();
        // SAFETY: a complete create info for a live device.
        let image = unsafe { dev.create_image(&create, None) }
            .map_err(|_| SurfaceError::Allocation { bytes })?;

        let fail = |image: vk::Image, memory: Option<vk::DeviceMemory>| {
            // SAFETY: both were created on this device and are unused.
            unsafe {
                if let Some(memory) = memory {
                    dev.free_memory(memory, None);
                }
                dev.destroy_image(image, None);
            }
            SurfaceError::Allocation { bytes }
        };

        // SAFETY: a live image of this device.
        let requirements = unsafe { dev.get_image_memory_requirements(image) };
        let Some(type_index) = exporter.memory_type(
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        ) else {
            return Err(fail(image, None));
        };
        let mut export = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(type_index)
            .push_next(&mut export)
            .push_next(&mut dedicated);
        // SAFETY: a valid allocate info for a live device.
        let memory = match unsafe { dev.allocate_memory(&alloc, None) } {
            Ok(memory) => memory,
            Err(_) => return Err(fail(image, None)),
        };
        // SAFETY: fresh image, fresh dedicated memory of its requirements.
        if unsafe { dev.bind_image_memory(image, memory, 0) }.is_err() {
            return Err(fail(image, Some(memory)));
        }

        // Asked, not assumed: the driver chooses the pitch, and both
        // importers have to be told what it chose.
        let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
        // SAFETY: a live image created with DRM_FORMAT_MODIFIER tiling.
        let asked = unsafe {
            exporter
                .modifiers
                .get_image_drm_format_modifier_properties(image, &mut chosen)
        };
        if asked.is_err() || chosen.drm_format_modifier != DRM_FORMAT_MOD_LINEAR {
            return Err(fail(image, Some(memory)));
        }
        let subresource = vk::ImageSubresource {
            aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            mip_level: 0,
            array_layer: 0,
        };
        // SAFETY: a live DRM-modifier image; plane 0 exists (single-plane
        // format, single memory plane for LINEAR).
        let layout = unsafe { dev.get_image_subresource_layout(image, subresource) };

        let get = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        // SAFETY: memory allocated exportable as DMA_BUF on this device.
        let raw = match unsafe { exporter.external_fd.get_memory_fd(&get) } {
            Ok(fd) if fd >= 0 => fd,
            _ => return Err(fail(image, Some(memory))),
        };
        // SAFETY: `vkGetMemoryFdKHR` returns a new descriptor the caller
        // owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        Ok(Self {
            exporter: Arc::clone(&exporter),
            image,
            memory,
            fd,
            desc,
            pitch: layout.row_pitch,
            offset: layout.offset,
        })
    }

    /// The dma-buf. Borrowed: an importer that keeps the buffer past its
    /// call duplicates it (a Vulkan import consumes the descriptor it is
    /// given — C-11's finding 3).
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Bytes between rows.
    pub fn pitch(&self) -> u64 {
        self.pitch
    }

    /// The first byte of the plane in the buffer.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// The DRM format modifier: always LINEAR (see the module docs).
    pub fn modifier(&self) -> u64 {
        DRM_FORMAT_MOD_LINEAR
    }

    /// What this plane was allocated as.
    pub fn desc(&self) -> SurfaceDesc {
        self.desc
    }

    /// Copy the plane's samples to host memory, tightly packed
    /// (`width * bytes_per_element` bytes a row).
    ///
    /// **A diagnostic door, not a data path**: a PNG of a received frame, a
    /// test that checks a decoder's pixels. It is the staging copy the
    /// whole of this module exists to keep off the frame path, and it
    /// waits for the GPU. Nothing on a receive path calls it.
    pub fn read(&self) -> Result<Vec<u8>, SurfaceError> {
        let bytes = self.desc.bytes();
        let mut out = vec![0u8; bytes];
        self.transfer(bytes, Direction::Read(&mut out))?;
        Ok(out)
    }

    /// Fill the plane from tightly packed host samples — the mirror of
    /// [`read`](Self::read), for a test or a CPU producer. Same caveat.
    pub fn write(&self, samples: &[u8]) -> Result<(), SurfaceError> {
        let bytes = self.desc.bytes();
        if samples.len() < bytes {
            return Err(SurfaceError::Allocation { bytes });
        }
        self.transfer(bytes, Direction::Write(&samples[..bytes]))
    }

    fn transfer(&self, bytes: usize, direction: Direction<'_>) -> Result<(), SurfaceError> {
        let e = &self.exporter;
        let dev = &e.device;
        let transfer = e.transfer.lock().unwrap_or_else(|p| p.into_inner());
        let staging = Staging::new(e, bytes)?;

        if let Direction::Write(samples) = &direction {
            staging.bytes_mut()[..bytes].copy_from_slice(samples);
        }

        let alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(transfer.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool is this device's and is held under the lock.
        let cmd = unsafe { dev.allocate_command_buffers(&alloc) }
            .map_err(|_| SurfaceError::Allocation { bytes })?[0];
        let result = (|| {
            // SAFETY: recording a fresh command buffer from a pool held
            // under the lock; every handle referenced is this device's.
            unsafe {
                dev.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .ok()?;
                let range = vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                };
                // Acquired from whoever wrote it last (another device, via
                // the dma-buf) in GENERAL, and handed back the same way:
                // a LINEAR image has one physical layout, so the layout
                // names are a formality both sides agree on.
                let acquire = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(match direction {
                        Direction::Read(_) => vk::AccessFlags::TRANSFER_READ,
                        Direction::Write(_) => vk::AccessFlags::TRANSFER_WRITE,
                    })
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                    .dst_queue_family_index(transfer.family)
                    .image(self.image)
                    .subresource_range(range);
                dev.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[acquire],
                );
                let region = vk::BufferImageCopy::default()
                    .buffer_row_length(0)
                    .buffer_image_height(0)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D {
                        width: self.desc.width as u32,
                        height: self.desc.height as u32,
                        depth: 1,
                    });
                match direction {
                    Direction::Read(_) => dev.cmd_copy_image_to_buffer(
                        cmd,
                        self.image,
                        vk::ImageLayout::GENERAL,
                        staging.buffer,
                        &[region],
                    ),
                    Direction::Write(_) => dev.cmd_copy_buffer_to_image(
                        cmd,
                        staging.buffer,
                        self.image,
                        vk::ImageLayout::GENERAL,
                        &[region],
                    ),
                }
                let release = vk::ImageMemoryBarrier::default()
                    .src_access_mask(match direction {
                        Direction::Read(_) => vk::AccessFlags::TRANSFER_READ,
                        Direction::Write(_) => vk::AccessFlags::TRANSFER_WRITE,
                    })
                    .dst_access_mask(vk::AccessFlags::empty())
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(transfer.family)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                    .image(self.image)
                    .subresource_range(range);
                let host = vk::BufferMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .buffer(staging.buffer)
                    .offset(0)
                    .size(vk::WHOLE_SIZE);
                dev.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE | vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[host],
                    &[release],
                );
                dev.end_command_buffer(cmd).ok()?;
                let cmds = [cmd];
                let submit = vk::SubmitInfo::default().command_buffers(&cmds);
                dev.queue_submit(transfer.queue, &[submit], vk::Fence::null())
                    .ok()?;
                dev.queue_wait_idle(transfer.queue).ok()?;
            }
            Some(())
        })();
        // SAFETY: the queue is idle (or the submit never happened), so the
        // command buffer is not pending.
        unsafe { dev.free_command_buffers(transfer.pool, &[cmd]) };
        result.ok_or(SurfaceError::Allocation { bytes })?;

        if let Direction::Read(out) = direction {
            out.copy_from_slice(&staging.bytes_mut()[..bytes]);
        }
        Ok(())
    }
}

enum Direction<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

/// A host-visible buffer, for the diagnostic transfer only.
struct Staging<'a> {
    exporter: &'a Exporter,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: usize,
}

impl<'a> Staging<'a> {
    fn new(e: &'a Exporter, size: usize) -> Result<Self, SurfaceError> {
        let dev = &e.device;
        let err = SurfaceError::Allocation { bytes: size };
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: a valid create info on a live device.
        let buffer = unsafe { dev.create_buffer(&info, None) }.map_err(|_| err)?;
        // SAFETY: a live buffer.
        let req = unsafe { dev.get_buffer_memory_requirements(buffer) };
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let Some(type_index) = e
            .memory_type(
                req.memory_type_bits,
                host | vk::MemoryPropertyFlags::HOST_CACHED,
            )
            .or_else(|| e.memory_type(req.memory_type_bits, host))
        else {
            // SAFETY: unused buffer of this device.
            unsafe { dev.destroy_buffer(buffer, None) };
            return Err(err);
        };
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(type_index);
        // SAFETY: valid allocate info.
        let memory = match unsafe { dev.allocate_memory(&alloc, None) } {
            Ok(m) => m,
            Err(_) => {
                // SAFETY: unused buffer of this device.
                unsafe { dev.destroy_buffer(buffer, None) };
                return Err(err);
            }
        };
        // SAFETY: fresh memory of the buffer's requirements; mapped whole.
        let ptr = unsafe {
            dev.bind_buffer_memory(buffer, memory, 0).and_then(|_| {
                dev.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
            })
        };
        match ptr {
            Ok(ptr) => Ok(Self {
                exporter: e,
                buffer,
                memory,
                ptr: ptr.cast(),
                size,
            }),
            Err(_) => {
                // SAFETY: unused objects of this device.
                unsafe {
                    dev.free_memory(memory, None);
                    dev.destroy_buffer(buffer, None);
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::mut_from_ref)]
    fn bytes_mut(&self) -> &mut [u8] {
        // SAFETY: a live coherent mapping of at least `size` bytes, used by
        // one thread under the exporter's transfer lock, and never while
        // the GPU is writing it (the queue is idle around every use).
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.size) }
    }
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        let dev = &self.exporter.device;
        // SAFETY: the queue was idled before this drops; both objects are
        // this device's.
        unsafe {
            dev.unmap_memory(self.memory);
            dev.free_memory(self.memory, None);
            dev.destroy_buffer(self.buffer, None);
        }
    }
}

impl Drop for DmaBufPlane {
    fn drop(&mut self) {
        let dev = &self.exporter.device;
        // SAFETY: nothing on this device references the image outside a
        // `transfer`, which holds `&self` and has returned. Importers hold
        // their own duplicated descriptors, so freeing this device's
        // memory object does not free the buffer out from under them.
        unsafe {
            dev.destroy_image(self.image, None);
            dev.free_memory(self.memory, None);
        }
    }
}

/// Three planes — a planar frame on the GPU, as dma-bufs.
///
/// [`crate::PlanarSurfaces`]' Linux counterpart: per-plane descriptions,
/// three independent buffers, and nothing here knows what 4:4:4 means.
#[derive(Debug)]
pub struct PlanarDmaBufs {
    planes: [DmaBufPlane; 3],
}

impl PlanarDmaBufs {
    /// Allocate three planes, each described by its own [`SurfaceDesc`].
    pub fn new(descs: [SurfaceDesc; 3]) -> Result<Self, SurfaceError> {
        Ok(Self {
            planes: [
                DmaBufPlane::new(descs[0])?,
                DmaBufPlane::new(descs[1])?,
                DmaBufPlane::new(descs[2])?,
            ],
        })
    }

    /// The three planes.
    pub fn planes(&self) -> &[DmaBufPlane; 3] {
        &self.planes
    }

    /// Bytes between rows, per plane, as the driver chose them.
    pub fn strides(&self) -> [usize; 3] {
        [
            self.planes[0].pitch as usize,
            self.planes[1].pitch as usize,
            self.planes[2].pitch as usize,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine with no Vulkan GPU skips rather than fails: the gate runs
    /// on boxes that have none, and "no dma-buf here" is this module's
    /// documented answer there.
    fn planes_or_skip(descs: [SurfaceDesc; 3]) -> Option<PlanarDmaBufs> {
        match PlanarDmaBufs::new(descs) {
            Ok(p) => Some(p),
            Err(SurfaceError::Unsupported) => {
                eprintln!("no dma-buf capable Vulkan device here; skipping");
                None
            }
            Err(e) => panic!("allocation failed on a machine that has a device: {e}"),
        }
    }

    #[test]
    fn three_planes_have_three_different_buffers_and_a_real_pitch() {
        let Some(planes) = planes_or_skip([SurfaceDesc::plane(1920, 1080, 2); 3]) else {
            return;
        };
        let fds: Vec<i32> = planes
            .planes()
            .iter()
            .map(|p| std::os::fd::AsRawFd::as_raw_fd(&p.fd()))
            .collect();
        assert_ne!(fds[0], fds[1]);
        assert_ne!(fds[1], fds[2]);
        for p in planes.planes() {
            assert!(p.pitch() >= 1920 * 2, "pitch {}", p.pitch());
            assert_eq!(p.modifier(), DRM_FORMAT_MOD_LINEAR);
        }
    }

    /// The diagnostic doors, round trip: what goes in comes back, sample
    /// for sample, through GPU memory at the driver's pitch.
    #[test]
    fn a_plane_written_reads_back_the_same_samples() {
        let Some(planes) = planes_or_skip([
            SurfaceDesc::plane(33, 7, 2),
            SurfaceDesc::plane(33, 7, 1),
            SurfaceDesc::plane(16, 3, 2),
        ]) else {
            return;
        };
        for (i, plane) in planes.planes().iter().enumerate() {
            let bytes = plane.desc().bytes();
            let samples: Vec<u8> = (0..bytes).map(|b| (b * 7 + i) as u8).collect();
            plane.write(&samples).expect("write");
            assert_eq!(plane.read().expect("read"), samples, "plane {i}");
        }
    }
}
