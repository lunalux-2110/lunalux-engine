//! The frame a plugin is handed, and the frame it writes into.
//!
//! Two types rather than one mutable one, because the two directions have
//! genuinely different rules: an encode input is read and must not be
//! written, and a decode output is written and its previous contents mean
//! nothing. The C struct cannot express that distinction — one
//! `lunalux_codec_frame` serves both, and its plane pointers are
//! `uint8_t *` because the decode direction needs them to be — so the
//! distinction lives here, where Rust can hold it.
//!
//! # Two storages, which is ADR 0025 at the plugin boundary
//!
//! [`FrameStorage::HostPlanes`] is pointers and strides, and it is what a
//! CPU producer's frame is. [`FrameStorage::Surfaces`] is one `IOSurface`
//! **per plane**, handed over as themselves — a producer whose pixels are
//! already on the GPU pays no staging copy, and C-01 measured what that
//! saves: 2.24 ms/frame through the surface against 3.77 through host
//! memory, on the same content, with the same codec.
//!
//! Per-plane and not one surface is ruling 5: a planar codec takes planar
//! surfaces, and PyroWave's GPU entry point takes three `IOSurfaceRef`s.
//! A host whose frame lives in a single surface has one plane's worth of
//! surface to offer and says so by handing over a one-entry slice.
//!
//! A plugin declares which kinds it accepts in `describe`, and this module
//! refuses to hand over one it did not — the alternative being a plugin
//! reading a null plane pointer because the host assumed.

use crate::abi;
use crate::error::CodecError;

#[cfg(target_os = "macos")]
use lunalux_surface::Surface;

#[cfg(target_os = "linux")]
use lunalux_surface::DmaBufPlane;

use crate::plugin::{Chroma, Depth};

/// One plane of a frame being read.
#[derive(Debug, Clone, Copy)]
pub struct Plane<'a> {
    /// The plane's bytes: `rows` rows of `stride` bytes.
    pub data: &'a [u8],
    /// Bytes per row, which may exceed the row's meaningful width.
    pub stride: usize,
}

/// One plane of a frame being written.
#[derive(Debug)]
pub struct PlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
}

/// Where a frame's pixels are.
#[derive(Debug)]
pub enum FrameStorage<'a> {
    /// Pointers and strides into host memory.
    HostPlanes(&'a [Plane<'a>]),
    /// One platform surface per plane, handed over as themselves
    /// (ruling 5).
    #[cfg(target_os = "macos")]
    Surfaces(&'a [&'a Surface]),
    /// One dma-buf per plane (ruling 10), the Linux GPU-resident kind.
    #[cfg(target_os = "linux")]
    DmaBufs(&'a [&'a DmaBufPlane]),
}

/// Where a frame being written is.
#[derive(Debug)]
pub enum FrameStorageMut<'a> {
    HostPlanes(&'a mut [PlaneMut<'a>]),
    #[cfg(target_os = "macos")]
    Surfaces(&'a mut [&'a mut Surface]),
    /// One dma-buf per plane (ruling 10), the Linux GPU-resident kind: the
    /// decoder writes the host's GPU buffer and nothing crosses PCIe
    /// (LX-09). Handed over only to a plugin that declared `CAP_SURFACE`.
    #[cfg(target_os = "linux")]
    DmaBufs(&'a [&'a DmaBufPlane]),
}

/// A frame handed to an encoder.
#[derive(Debug)]
pub struct CodecFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub chroma: Chroma,
    pub depth: Depth,
    pub storage: FrameStorage<'a>,
}

/// A frame a decoder writes into.
#[derive(Debug)]
pub struct CodecFrameMut<'a> {
    pub width: u32,
    pub height: u32,
    pub chroma: Chroma,
    pub depth: Depth,
    pub storage: FrameStorageMut<'a>,
}

impl<'a> CodecFrame<'a> {
    /// A frame that is one packed plane — what this engine's wire-native
    /// buffers are, and what the coded path hands a codec that takes host
    /// planes.
    pub fn packed(
        width: u32,
        height: u32,
        chroma: Chroma,
        depth: Depth,
        plane: &'a [Plane<'a>],
    ) -> Self {
        Self {
            width,
            height,
            chroma,
            depth,
            storage: FrameStorage::HostPlanes(plane),
        }
    }

    /// Whether this frame is a GPU-resident one a plugin must have
    /// declared `CAP_SURFACE` to be handed.
    pub(crate) fn is_surface(&self) -> bool {
        match self.storage {
            FrameStorage::HostPlanes(_) => false,
            #[cfg(target_os = "macos")]
            FrameStorage::Surfaces(_) => true,
            #[cfg(target_os = "linux")]
            FrameStorage::DmaBufs(_) => true,
        }
    }

    /// The C frame; `dmabuf` as for [`CodecFrameMut::as_abi`].
    pub(crate) fn to_abi(
        &self,
        codec: &str,
        dmabuf: &mut [abi::DmabufPlane; abi::MAX_SURFACES],
    ) -> Result<abi::Frame, CodecError> {
        #[cfg(not(target_os = "linux"))]
        let _ = dmabuf;
        let mut frame = abi::Frame {
            kind: abi::FRAME_HOST_PLANES,
            width: self.width,
            height: self.height,
            chroma: self.chroma.bit(),
            depth: self.depth.bit(),
            ..Default::default()
        };
        match &self.storage {
            FrameStorage::HostPlanes(planes) => {
                if planes.is_empty() {
                    return Err(CodecError::EmptyFrame {
                        codec: codec.to_string(),
                    });
                }
                if planes.len() > abi::MAX_PLANES {
                    return Err(CodecError::TooManyPlanes {
                        codec: codec.to_string(),
                        found: planes.len(),
                        max: abi::MAX_PLANES,
                    });
                }
                frame.plane_count = planes.len() as u32;
                for (i, plane) in planes.iter().enumerate() {
                    // Cast away const because the C struct is shared with
                    // the decode direction, which writes. The ABI says an
                    // encode input is read-only, and a plugin that writes
                    // one is breaking the contract, not exercising it.
                    frame.planes[i] = plane.data.as_ptr().cast_mut();
                    frame.strides[i] = plane.stride;
                }
            }
            #[cfg(target_os = "macos")]
            FrameStorage::Surfaces(surfaces) => {
                if surfaces.is_empty() {
                    return Err(CodecError::EmptyFrame {
                        codec: codec.to_string(),
                    });
                }
                if surfaces.len() > abi::MAX_SURFACES {
                    return Err(CodecError::TooManySurfaces {
                        codec: codec.to_string(),
                        found: surfaces.len(),
                        max: abi::MAX_SURFACES,
                    });
                }
                frame.kind = abi::FRAME_IOSURFACE;
                for (i, surface) in surfaces.iter().enumerate() {
                    frame.surfaces[i] = surface.as_ptr();
                }
            }
            #[cfg(target_os = "linux")]
            FrameStorage::DmaBufs(planes) => {
                if planes.is_empty() {
                    return Err(CodecError::EmptyFrame {
                        codec: codec.to_string(),
                    });
                }
                if planes.len() > abi::MAX_SURFACES {
                    return Err(CodecError::TooManySurfaces {
                        codec: codec.to_string(),
                        found: planes.len(),
                        max: abi::MAX_SURFACES,
                    });
                }
                frame.kind = abi::FRAME_DMABUF;
                describe_dmabufs(planes, dmabuf, &mut frame);
            }
        }
        Ok(frame)
    }
}

/// Fill ruling 10's descriptors for `planes` and point the frame at them.
///
/// `acquire_fence_fd` is -1 in both directions: every producer this engine
/// has finishes its writes before handing a frame over (the diagnostic
/// write door waits for its queue; a decode target is written by the
/// plugin itself), which is exactly what -1 promises.
#[cfg(target_os = "linux")]
fn describe_dmabufs(
    planes: &[&DmaBufPlane],
    dmabuf: &mut [abi::DmabufPlane; abi::MAX_SURFACES],
    frame: &mut abi::Frame,
) {
    use std::os::fd::AsRawFd;
    for (i, plane) in planes.iter().enumerate() {
        dmabuf[i] = abi::DmabufPlane {
            fd: plane.fd().as_raw_fd(),
            offset: plane.offset(),
            pitch: plane.pitch(),
            modifier: plane.modifier(),
            acquire_fence_fd: -1,
            ..abi::DmabufPlane::default()
        };
        frame.surfaces[i] = (&mut dmabuf[i] as *mut abi::DmabufPlane).cast();
    }
}

impl<'a> CodecFrameMut<'a> {
    /// A frame that is one packed plane, for a decoder to fill.
    pub fn packed(
        width: u32,
        height: u32,
        chroma: Chroma,
        depth: Depth,
        plane: &'a mut [PlaneMut<'a>],
    ) -> Self {
        Self {
            width,
            height,
            chroma,
            depth,
            storage: FrameStorageMut::HostPlanes(plane),
        }
    }

    /// Whether this frame is a GPU-resident one a plugin must have
    /// declared `CAP_SURFACE` to be handed.
    pub(crate) fn is_surface(&self) -> bool {
        match self.storage {
            FrameStorageMut::HostPlanes(_) => false,
            #[cfg(target_os = "macos")]
            FrameStorageMut::Surfaces(_) => true,
            #[cfg(target_os = "linux")]
            FrameStorageMut::DmaBufs(_) => true,
        }
    }

    /// The C frame. `dmabuf` is where a dma-buf frame's plane descriptors
    /// live for the call: the frame points into it, so the caller owns it
    /// for exactly as long as the frame is in the plugin's hands.
    pub(crate) fn as_abi(
        &mut self,
        codec: &str,
        dmabuf: &mut [abi::DmabufPlane; abi::MAX_SURFACES],
    ) -> Result<abi::Frame, CodecError> {
        #[cfg(not(target_os = "linux"))]
        let _ = dmabuf;
        let mut frame = abi::Frame {
            kind: abi::FRAME_HOST_PLANES,
            width: self.width,
            height: self.height,
            chroma: self.chroma.bit(),
            depth: self.depth.bit(),
            ..Default::default()
        };
        match &mut self.storage {
            FrameStorageMut::HostPlanes(planes) => {
                if planes.is_empty() {
                    return Err(CodecError::EmptyFrame {
                        codec: codec.to_string(),
                    });
                }
                if planes.len() > abi::MAX_PLANES {
                    return Err(CodecError::TooManyPlanes {
                        codec: codec.to_string(),
                        found: planes.len(),
                        max: abi::MAX_PLANES,
                    });
                }
                frame.plane_count = planes.len() as u32;
                for (i, plane) in planes.iter_mut().enumerate() {
                    frame.planes[i] = plane.data.as_mut_ptr();
                    frame.strides[i] = plane.stride;
                }
            }
            #[cfg(target_os = "macos")]
            FrameStorageMut::Surfaces(surfaces) => {
                if surfaces.is_empty() {
                    return Err(CodecError::EmptyFrame {
                        codec: codec.to_string(),
                    });
                }
                if surfaces.len() > abi::MAX_SURFACES {
                    return Err(CodecError::TooManySurfaces {
                        codec: codec.to_string(),
                        found: surfaces.len(),
                        max: abi::MAX_SURFACES,
                    });
                }
                frame.kind = abi::FRAME_IOSURFACE;
                for (i, surface) in surfaces.iter().enumerate() {
                    frame.surfaces[i] = surface.as_ptr();
                }
            }
            #[cfg(target_os = "linux")]
            FrameStorageMut::DmaBufs(planes) => {
                if planes.is_empty() {
                    return Err(CodecError::EmptyFrame {
                        codec: codec.to_string(),
                    });
                }
                if planes.len() > abi::MAX_SURFACES {
                    return Err(CodecError::TooManySurfaces {
                        codec: codec.to_string(),
                        found: planes.len(),
                        max: abi::MAX_SURFACES,
                    });
                }
                frame.kind = abi::FRAME_DMABUF;
                describe_dmabufs(planes, dmabuf, &mut frame);
            }
        }
        Ok(frame)
    }
}
