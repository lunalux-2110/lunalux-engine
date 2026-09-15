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
}

/// Where a frame being written is.
#[derive(Debug)]
pub enum FrameStorageMut<'a> {
    HostPlanes(&'a mut [PlaneMut<'a>]),
    #[cfg(target_os = "macos")]
    Surfaces(&'a mut [&'a mut Surface]),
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

    pub(crate) fn to_abi(&self, codec: &str) -> Result<abi::Frame, CodecError> {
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
        }
        Ok(frame)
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

    pub(crate) fn as_abi(&mut self, codec: &str) -> Result<abi::Frame, CodecError> {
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
        }
        Ok(frame)
    }
}
