//! A frame buffer the GPU and the CPU can both see.
//!
//! ADR 0025 ("a frame may live on the GPU") gives `FrameBuf` a second
//! storage kind, and this crate is that kind: a reference-counted handle to
//! a platform surface, plus the CPU mapping a consumer needs when it wants
//! bytes after all. On Darwin that is an `IOSurface`, which is what Metal,
//! Core Video and Screen Capture all already speak — a producer whose
//! pixels are on the GPU hands over the surface it already owns instead of
//! paying the measured 1.5 ms/frame staging copy to push 12.4 MB through
//! host memory (C-01).
//!
//! It lives in its own crate rather than inside `lunalux-stream` because
//! two layers need it and neither is below the other: `lunalux-stream` for
//! [`FrameBuf`](../lunalux_stream/struct.FrameBuf.html)'s storage, and
//! `lunalux-codec-host` for the frame it hands a plugin that declared
//! `ACCEPTS_SURFACE`.
//!
//! # Portability
//!
//! [`Surface`] exists on macOS only, which ADR 0025 states plainly: the
//! surface kind is Darwin-specific, and so is the receive path already. On
//! every other platform this crate compiles to its error type and nothing
//! else, so a caller's `cfg` is about whether a surface can be *made*, not
//! about whether the code builds.

#![cfg_attr(docsrs, feature(doc_cfg))]

use thiserror::Error;

#[cfg(target_os = "macos")]
mod darwin;

#[cfg(target_os = "macos")]
pub use darwin::{MappedSurface, Surface, SurfaceMap};

/// Why a surface could not be created, adopted or mapped.
///
/// Every variant carries the platform's own return code where there is one,
/// because an `IOReturn` is the only thing that distinguishes "out of
/// memory" from "another process holds this exclusively", and a human
/// reading a log deserves the difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SurfaceError {
    /// This platform has no surface kind. Not a failure to be handled at
    /// runtime — a statement that the host-bytes path is the only one here.
    #[error("this platform has no GPU-shareable surface kind")]
    Unsupported,
    /// `IOSurfaceCreate` returned null: the properties describe a surface
    /// the kernel would not allocate (almost always a size).
    #[error("the system refused to allocate a {bytes}-byte surface")]
    Allocation { bytes: usize },
    /// A zero-sized surface was asked for. Refused rather than rounded up:
    /// a frame of no bytes is a caller bug, not a small frame.
    #[error("a surface needs at least one byte")]
    Empty,
    /// `IOSurfaceLock` failed. `code` is the raw `IOReturn`.
    #[error("locking the surface for CPU access failed (IOReturn {code:#x})")]
    Lock { code: i32 },
    /// The surface was mapped but its base address came back null, which
    /// would otherwise turn into a slice over address zero.
    #[error("the surface mapped to a null base address")]
    NullBaseAddress,
}

/// Shape of a surface to create.
///
/// Two sizes rather than one because a surface is an *image* to every
/// platform API that consumes it: a codec plugin that declared
/// `ACCEPTS_SURFACE` asks the surface itself how wide a row is, and a
/// linear blob one byte tall answers that question correctly for
/// wire-native packed bytes (which is what this engine's frames are —
/// row-major pgroups, not a planar texture).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceDesc {
    /// Elements per row.
    pub width: usize,
    /// Rows.
    pub height: usize,
    /// Bytes in one element.
    pub bytes_per_element: usize,
    /// A four-character code (`'BGRA'`, `'w30r'`, …), or 0 for "these are
    /// bytes and nothing has told anyone what they mean". Zero is what this
    /// engine uses for wire-native and coded data, which genuinely has no
    /// `OSType`.
    pub pixel_format: u32,
}

impl SurfaceDesc {
    /// A flat run of `bytes`: one row, one byte per element, no pixel
    /// format. What a wire-native frame or a coded bitstream is.
    pub fn linear(bytes: usize) -> Self {
        Self {
            width: bytes,
            height: 1,
            bytes_per_element: 1,
            pixel_format: 0,
        }
    }

    /// Bytes this description implies, ignoring any row padding the system
    /// adds (which [`Surface::len`] reports instead).
    pub fn bytes(&self) -> usize {
        self.width
            .saturating_mul(self.height)
            .saturating_mul(self.bytes_per_element)
    }
}

/// Creates a surface, or explains why this platform cannot.
///
/// The non-Darwin half of [`Surface::new`], present so that portable code
/// can call one function and get [`SurfaceError::Unsupported`] rather than
/// failing to compile.
#[cfg(not(target_os = "macos"))]
pub fn create(_desc: SurfaceDesc) -> Result<std::convert::Infallible, SurfaceError> {
    Err(SurfaceError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linear_description_is_its_own_byte_count() {
        let desc = SurfaceDesc::linear(5_529_600);
        assert_eq!(desc.bytes(), 5_529_600);
        assert_eq!(desc.height, 1);
        assert_eq!(desc.pixel_format, 0, "wire-native bytes have no OSType");
    }

    #[test]
    fn an_image_description_multiplies_out() {
        let desc = SurfaceDesc {
            width: 1920,
            height: 1080,
            bytes_per_element: 4,
            pixel_format: u32::from_be_bytes(*b"BGRA"),
        };
        assert_eq!(desc.bytes(), 1920 * 1080 * 4);
    }

    #[test]
    fn errors_say_what_a_human_can_act_on() {
        assert_eq!(
            SurfaceError::Lock { code: -536_870_206 }.to_string(),
            "locking the surface for CPU access failed (IOReturn 0xe00002c2)"
        );
        assert_eq!(
            SurfaceError::Allocation { bytes: 12 }.to_string(),
            "the system refused to allocate a 12-byte surface"
        );
    }
}
