//! An `IOSurface` plane, as a `wgpu` texture the compositor can write —
//! and, since LX-11, a dma-buf plane on Linux (see [`PlaneTextures`]'s
//! Linux `import_dmabufs`; the rest of these docs are the Darwin join).
//!
//! This is the join MV-02 turns on, and it is worth saying plainly what it
//! is and is not. It is **not** a copy, a readback, or a staging buffer: an
//! `IOSurface` is already memory the GPU addresses, Metal already makes a
//! texture from one, and `wgpu` already has a supported (unsafe) door for
//! adopting a backend texture it did not create. So the whole of this
//! module is four steps with no pixels moving through any of them:
//!
//! ```text
//!   IOSurfaceRef ──newTextureWithDescriptor:iosurface:plane:──▶ MTLTexture
//!                ──wgpu_hal::metal::Device::texture_from_raw──▶ hal texture
//!                ──wgpu::Device::create_texture_from_hal─────▶ wgpu::Texture
//!                ──create_view───────────────────────────────▶ the compositor writes here
//! ```
//!
//! The brief allowed one on-GPU copy — render to a wgpu texture and copy
//! into the surface — as a fallback if the import turned out to need an
//! upstream feature or an unreasonable hack. It needs neither: every call
//! above is a documented public API of the crate it belongs to, at the
//! versions this workspace already resolves, so the compositor writes the
//! surface *directly* and the copy is not paid. That is ADR 0025's
//! addendum arriving at its intended end state rather than approximating
//! it.
//!
//! # Why R16Unorm
//!
//! `lunalux-surface` gives a plane the `L016` four-character code and the
//! surface crate's docs say why: 16-bit samples are what an `R16Unorm`
//! texture reads, and ruling 3 puts 10-bit codes across the codec boundary
//! full-range in 16 bits. So the compositor writes `code_to_sample(c) /
//! 65535` and the plugin reads the same texels back as the same samples,
//! with the hardware's own unorm encoding in between and no arithmetic
//! anyone has to agree on. `R16Unorm` needs
//! [`wgpu::Features::TEXTURE_FORMAT_16BIT_NORM`], which the Metal backend
//! has and [`crate::gpu::GpuContext`] asks for when the adapter offers it.
//!
//! # Lifetime, and the one rule a caller must keep
//!
//! The texture **borrows** the surface: `create_texture_from_hal` is given
//! no drop callback, so `wgpu` releasing its last reference does nothing to
//! the `IOSurface`, whose lifetime stays with the `PlanarFrame` its pool
//! owns. Metal retains the surface for the texture's own life, so the
//! ordering is safe in both directions — but a caller that dropped the
//! frame and kept drawing into the texture would be drawing into a surface
//! nothing else could see. Hence [`PlaneTextures`] is built from a frame
//! and keyed on its pool slot, which is stable for the pool's whole life:
//! the frame comes and goes, the three surfaces behind a slot do not.

#[cfg(target_os = "macos")]
use std::ffi::c_void;

#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::runtime::ProtocolObject;
#[cfg(target_os = "macos")]
use objc2_io_surface::IOSurfaceRef;
#[cfg(target_os = "macos")]
use objc2_metal::{
    MTLDevice, MTLPixelFormat, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType,
    MTLTextureUsage,
};
use thiserror::Error;

/// The one texture format a plane of this engine's planar frames is.
pub const PLANE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R16Unorm;

/// Why an `IOSurface` could not become a texture.
///
/// Every variant is a configuration fault a person can act on, not a
/// runtime condition to retry: they all mean this machine or this device
/// cannot do the thing MV-02 exists to do, and the caller's answer is to
/// say so and not start a re-send rather than to fall back to staging.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InteropError {
    #[cfg(target_os = "macos")]
    #[error(
        "this wgpu device is not a Metal device, so an IOSurface cannot be imported into it \
         (the re-send needs the Metal backend)"
    )]
    NotMetal,
    #[error(
        "this GPU does not offer TEXTURE_FORMAT_16BIT_NORM, which a 10-bit plane needs: a \
         composed wall cannot be written as 16-bit samples here"
    )]
    No16BitNorm,
    #[error(
        "the frame's planes are host buffers, not platform surfaces — there is nothing to import"
    )]
    NotASurface,
    #[cfg(target_os = "macos")]
    #[error("Metal refused to make a {width}x{height} texture from the {plane} plane's IOSurface")]
    TextureRefused {
        plane: &'static str,
        width: u32,
        height: u32,
    },
    /// LX-11: the Linux import is through Vulkan, as LX-09's is.
    #[cfg(target_os = "linux")]
    #[error(
        "this wgpu device is not a Vulkan device, so a dma-buf cannot be imported into it (the \
         re-send needs the Vulkan backend)"
    )]
    NotVulkan,
    #[cfg(target_os = "linux")]
    #[error("the {plane} plane's dma-buf could not be imported: {reason}")]
    DmaBufRefused { plane: &'static str, reason: String },
}

/// Names for error messages, in plane order — the same three
/// `st2110-core::planar` uses.
const PLANE_NAMES: [&str; 3] = ["Y", "Cb", "Cr"];

/// The three plane textures of one planar frame, and the views a compute
/// pass binds.
///
/// Built once per pool slot and kept for the pool's life: wrapping a
/// surface is a real allocation, and doing it per frame would be exactly
/// the kind of steady-state allocation `packet-model.md` rule 1 forbids —
/// 60 texture creations a second to avoid one integer of bookkeeping.
pub struct PlaneTextures {
    #[allow(dead_code)]
    textures: [wgpu::Texture; 3],
    views: [wgpu::TextureView; 3],
    /// LX-11: the same memory as two bytes a sample (`Rg8Unorm`), which is
    /// what the pgroup pack reads (`planar_view`'s `pack_planar`). Linux
    /// only, where a plane is imported as `R8G8` in the first place.
    #[cfg(target_os = "linux")]
    bytes: [wgpu::TextureView; 3],
}

impl PlaneTextures {
    /// Import three `IOSurface` handles as three writable textures.
    ///
    /// `samples` and `rows` are per plane, because 4:4:4 and 4:2:2 differ
    /// in exactly that and asking the geometry is how this module avoids
    /// having an opinion about chroma.
    ///
    /// # Safety
    ///
    /// The handles must be live `IOSurfaceRef`s of at least the given
    /// dimensions at 2 bytes per element, and must outlive the returned
    /// textures. Both hold when they come from a
    /// `lunalux_stream::PlanarFrame` whose pool is alive, which is the
    /// only way this crate calls it.
    #[cfg(target_os = "macos")]
    pub unsafe fn import(
        device: &wgpu::Device,
        handles: [*mut c_void; 3],
        samples: [usize; 3],
        rows: [u32; 3],
    ) -> Result<Self, InteropError> {
        if !device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
        {
            return Err(InteropError::No16BitNorm);
        }

        let mut textures = Vec::with_capacity(3);
        for (index, handle) in handles.iter().enumerate() {
            let (width, height) = (samples[index] as u32, rows[index]);
            if handle.is_null() {
                return Err(InteropError::NotASurface);
            }
            // SAFETY: the caller promises a live IOSurfaceRef; the cast is
            // to the opaque CF type objc2 uses for one, which carries no
            // data of its own.
            let surface: &IOSurfaceRef = unsafe { &*handle.cast::<IOSurfaceRef>() };
            textures.push(unsafe {
                import_plane(
                    device,
                    surface,
                    PLANE_NAMES[index],
                    (width, height),
                    Access::Written,
                )?
            });
        }

        let textures: [wgpu::Texture; 3] = textures
            .try_into()
            .unwrap_or_else(|_| unreachable!("exactly three planes were pushed"));
        let views = [
            plane_view(&textures[0]),
            plane_view(&textures[1]),
            plane_view(&textures[2]),
        ];
        Ok(Self { textures, views })
    }

    /// The three views, in plane order, for a bind group.
    pub fn views(&self) -> &[wgpu::TextureView; 3] {
        &self.views
    }

    /// The same three planes read as two bytes a sample (LX-11), in plane
    /// order: what the pgroup pack binds.
    #[cfg(target_os = "linux")]
    pub(crate) fn byte_views(&self) -> &[wgpu::TextureView; 3] {
        &self.bytes
    }
}

/// LX-11: a planar frame's three dma-bufs as writable plane textures.
///
/// The Linux side of the same join, through Vulkan as LX-09's read-only
/// import is (`planar_view`):
///
/// ```text
///   dma-buf ──texture_from_dmabuf_fd (R8G8, MUTABLE_FORMAT)──▶ hal texture
///           ──create_texture_from_hal──────────────────────▶ wgpu::Texture
///           ──create_view(R16Unorm)──▶ the compositor writes here
///           ──create_view(Rg8Unorm)──▶ the pgroup pack reads here
/// ```
///
/// **Why `R8G8` and a view, not `R16Unorm`.** C-11 found that the A6000's
/// driver lists no DRM format modifiers for any 16-bit-per-component
/// format, so no dma-buf can be imported as `R16_UNORM` there. The plugin
/// imports a plane as `R8G8_UNORM` and reads it through an `R16_UNORM`
/// view; both are in Vulkan's 16-bit compatibility class, so the view is
/// the same bytes. This does the same, so the compose shader is the one
/// the Mac runs, writing `R16Unorm` texels, unchanged.
#[cfg(target_os = "linux")]
impl PlaneTextures {
    /// Import the three dma-bufs of one planar frame.
    ///
    /// Each import holds a duplicate of its plane's descriptor, and the
    /// Vulkan memory it makes keeps the buffer alive, so the textures
    /// outlive the frame that lent the planes safely. What they may not do
    /// is be *written* while the frame is someone else's: the compositor
    /// keys them on the frame's pool slot and writes a slot only while it
    /// holds that slot's frame, which is the rule `PlanarFrame::slot`
    /// exists for.
    pub fn import_dmabufs(
        device: &wgpu::Device,
        planes: &[lunalux_surface::DmaBufPlane; 3],
    ) -> Result<Self, InteropError> {
        if !device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
        {
            return Err(InteropError::No16BitNorm);
        }
        let textures = [
            import_written_dmabuf(device, &planes[0], PLANE_NAMES[0])?,
            import_written_dmabuf(device, &planes[1], PLANE_NAMES[1])?,
            import_written_dmabuf(device, &planes[2], PLANE_NAMES[2])?,
        ];
        let view = |texture: &wgpu::Texture, format, usage| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("wall plane"),
                format: Some(format),
                usage: Some(usage),
                ..Default::default()
            })
        };
        let views = textures
            .each_ref()
            .map(|t| view(t, PLANE_FORMAT, wgpu::TextureUsages::STORAGE_BINDING));
        let bytes = textures.each_ref().map(|t| {
            view(
                t,
                wgpu::TextureFormat::Rg8Unorm,
                wgpu::TextureUsages::TEXTURE_BINDING,
            )
        });
        Ok(Self {
            textures,
            views,
            bytes,
        })
    }
}

/// One plane: dma-buf → hal texture (`R8G8`, viewable as `R16`) →
/// `wgpu::Texture`.
#[cfg(target_os = "linux")]
fn import_written_dmabuf(
    device: &wgpu::Device,
    plane: &lunalux_surface::DmaBufPlane,
    name: &'static str,
) -> Result<wgpu::Texture, InteropError> {
    let refused = |reason: String| InteropError::DmaBufRefused {
        plane: name,
        reason,
    };
    let desc = plane.desc();
    if desc.bytes_per_element != 2 {
        return Err(refused(format!(
            "a {}-byte sample, where a 10-bit plane is two",
            desc.bytes_per_element
        )));
    }
    let size = wgpu::Extent3d {
        width: desc.width as u32,
        height: desc.height as u32,
        depth_or_array_layers: 1,
    };
    let format = wgpu::TextureFormat::Rg8Unorm;
    // A duplicate: the import consumes the descriptor it is given, and the
    // frame's own belongs to its pool.
    let fd = plane
        .fd()
        .try_clone_to_owned()
        .map_err(|e| refused(format!("duplicating the descriptor: {e}")))?;
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("wall plane"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::wgt::TextureUses::RESOURCE | wgpu::wgt::TextureUses::STORAGE_WRITE_ONLY,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        // Non-empty is what makes wgpu-hal create the image
        // MUTABLE_FORMAT with a format list: the `R16Unorm` view needs it.
        view_formats: vec![PLANE_FORMAT],
    };
    let hal_texture = {
        // SAFETY: `as_hal` lends the backend device for the guard's life,
        // and the import happens inside it.
        let hal_device =
            unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }.ok_or(InteropError::NotVulkan)?;
        // SAFETY: `fd` is a live dma-buf of exactly this layout — modifier,
        // pitch and offset are the allocator's own answers — and the device
        // was created with VULKAN_EXTERNAL_MEMORY_DMA_BUF when the adapter
        // offered it (the call refuses when not).
        unsafe {
            hal_device.texture_from_dmabuf_fd(
                fd,
                &hal_desc,
                plane.modifier(),
                plane.pitch(),
                plane.offset(),
            )
        }
        .map_err(|e| refused(format!("the driver refused it: {e}")))?
    };
    let descriptor = wgpu::TextureDescriptor {
        label: Some("wall plane"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[PLANE_FORMAT],
    };
    // SAFETY: the hal texture was created on this device from the
    // descriptor above, with `R16Unorm` in its format list. Nothing reads
    // a texel before the compositor has written it — the clear covers the
    // whole raster on a slot's first frame — so UNINITIALIZED is true, and
    // on a LINEAR image the layout change it implies moves no bytes.
    Ok(unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
            hal_texture,
            &descriptor,
            wgpu::wgt::TextureUses::UNINITIALIZED,
        )
    })
}

#[cfg(target_os = "macos")]
fn plane_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        label: Some("wall plane"),
        ..Default::default()
    })
}

/// A decoded plane, read-only, as the viewer's `unpack_planar` pass reads
/// it (V-06): the same `IOSurface` memory the decoder wrote, adopted as a
/// sampled texture of this device.
///
/// **`Rg8Unorm`, not `R16Unorm`**, for the Linux import's reason: the
/// shader entry both platforms run reads a 16-bit sample as its two bytes
/// and puts them back together, so the colour conversion is one function
/// whatever the platform. Metal only asks that the texture's texel be the
/// surface's element size, and two bytes is two bytes. It also means this
/// import needs no optional feature, where the compositor's writable
/// `R16Unorm` needs `TEXTURE_FORMAT_16BIT_NORM`.
///
/// # Safety
///
/// `handle` must be a live `IOSurfaceRef` of at least `width` x `height`
/// at two bytes per element. Metal retains the surface for the returned
/// texture's life, so the texture may outlive the frame that lent the
/// handle — but the pixels are only the frame's while the frame is held.
#[cfg(target_os = "macos")]
pub(crate) unsafe fn import_decoded_plane(
    device: &wgpu::Device,
    handle: *mut c_void,
    plane: &'static str,
    width: u32,
    height: u32,
) -> Result<wgpu::Texture, InteropError> {
    if handle.is_null() {
        return Err(InteropError::NotASurface);
    }
    // SAFETY: the caller promises a live IOSurfaceRef; the cast is to the
    // opaque CF type objc2 uses for one.
    let surface: &IOSurfaceRef = unsafe { &*handle.cast::<IOSurfaceRef>() };
    unsafe { import_plane(device, surface, plane, (width, height), Access::Read) }
}

/// What a plane texture is for, which decides its format and usage.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
enum Access {
    /// The compositor writes it: `R16Unorm`, storage and sampled.
    Written,
    /// The viewer reads a decoded plane: `Rg8Unorm`, sampled only.
    Read,
}

/// One plane: `IOSurface` → `MTLTexture` → hal texture → `wgpu::Texture`.
///
/// # Safety
///
/// `surface` must be a live `IOSurface` of at least `width` x `height` at
/// two bytes per element, and must outlive the returned texture.
#[cfg(target_os = "macos")]
unsafe fn import_plane(
    device: &wgpu::Device,
    surface: &IOSurfaceRef,
    plane: &'static str,
    (width, height): (u32, u32),
    access: Access,
) -> Result<wgpu::Texture, InteropError> {
    let refused = || InteropError::TextureRefused {
        plane,
        width,
        height,
    };
    let (format, mtl_format, mtl_usage, usage, label) = match access {
        // Read as well as written: the compositor writes, and a snapshot or
        // a test reads the same texels back without a second import.
        Access::Written => (
            PLANE_FORMAT,
            MTLPixelFormat::R16Unorm,
            MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite,
            wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            "wall plane",
        ),
        Access::Read => (
            wgpu::TextureFormat::Rg8Unorm,
            MTLPixelFormat::RG8Unorm,
            MTLTextureUsage::ShaderRead,
            wgpu::TextureUsages::TEXTURE_BINDING,
            "decoded plane",
        ),
    };

    // SAFETY: `as_hal` hands out the backend device for as long as the
    // guard lives, and everything below happens inside that borrow.
    let hal_device = unsafe { device.as_hal::<wgpu::hal::api::Metal>() };
    let hal_device = hal_device.ok_or(InteropError::NotMetal)?;

    let descriptor = MTLTextureDescriptor::new();
    descriptor.setTextureType(MTLTextureType::Type2D);
    descriptor.setPixelFormat(mtl_format);
    descriptor.setWidth(width as usize);
    descriptor.setHeight(height as usize);
    descriptor.setMipmapLevelCount(1);
    descriptor.setUsage(mtl_usage);
    // An IOSurface is memory both processors address, which is what
    // `Shared` means — and what makes the plugin's own texture over the
    // same surface see what this one wrote.
    descriptor.setStorageMode(MTLStorageMode::Shared);

    let raw: Retained<ProtocolObject<dyn MTLTexture>> = hal_device
        .raw_device()
        .newTextureWithDescriptor_iosurface_plane(&descriptor, surface, 0)
        .ok_or_else(refused)?;

    let copy_size = wgpu::hal::CopyExtent {
        width,
        height,
        depth: 1,
    };
    // SAFETY: `raw` was just created on this device, matches the
    // descriptor below in format and size, and is initialized (an
    // IOSurface is zero-filled by the kernel, and the compositor writes
    // every texel of it before anything reads one anyway).
    let hal_texture = unsafe {
        wgpu::hal::metal::Device::texture_from_raw(
            raw,
            format,
            MTLTextureType::Type2D,
            1,
            1,
            copy_size,
            // No drop callback: wgpu borrows this surface and never
            // releases it. The `PlanarFrame`'s pool owns it, and Metal
            // retains it for the MTLTexture's own life.
            None,
        )
    };

    let descriptor = wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        view_formats: &[],
    };
    // SAFETY: the hal texture was made from this device's own MTLDevice,
    // respects `descriptor`, and is initialized.
    Ok(unsafe {
        device.create_texture_from_hal::<wgpu::hal::api::Metal>(
            hal_texture,
            &descriptor,
            wgpu::wgt::TextureUses::UNINITIALIZED,
        )
    })
}
