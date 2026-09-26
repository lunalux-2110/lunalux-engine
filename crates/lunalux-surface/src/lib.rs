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
//! surface kind is Darwin-specific. Linux has its own GPU-resident kind
//! since LX-09 — [`PlanarDmaBufs`], three dma-bufs, the engine's half of
//! `codec-plugin.md` Ruling 10 — and it is planar-only: there is no Linux
//! counterpart of a *linear* `Surface` because no Linux path needs one. On
//! every other platform this crate compiles to its error type and nothing
//! else, so a caller's `cfg` is about whether a surface can be *made*, not
//! about whether the code builds.

#![cfg_attr(docsrs, feature(doc_cfg))]

use thiserror::Error;

#[cfg(target_os = "macos")]
mod darwin;

#[cfg(target_os = "macos")]
pub use darwin::{MappedSurface, Surface, SurfaceMap};

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::{dmabuf_device_name, DmaBufPlane, PlanarDmaBufs, DRM_FORMAT_MOD_LINEAR};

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
    ///
    /// **This is the ST 2110-20 path's shape and it is unchanged.** The
    /// coded path takes [`plane`](Self::plane) instead — see
    /// [`PlanarSurfaces`].
    pub fn linear(bytes: usize) -> Self {
        Self {
            width: bytes,
            height: 1,
            bytes_per_element: 1,
            pixel_format: 0,
        }
    }

    /// One plane of a planar frame: `samples` per row, `rows` of them,
    /// each sample `bytes_per_sample` wide.
    ///
    /// ADR 0025's 2026-09-14 addendum. A planar codec behind
    /// `codec-plugin.md` takes per-plane surfaces (`surfaces[3]`, ruling
    /// 5), and it wraps each one as a texture — so unlike a linear
    /// surface, a plane surface has to describe itself as an *image*:
    /// width in samples rather than bytes, and an element size the wrap
    /// can match a pixel format to.
    ///
    /// The four-character code follows the element size, because that is
    /// what the Metal wrapper keys on: `L016` for 16-bit samples (which
    /// is what ruling 3's full-range 16-bit layout means, and what an
    /// `R16Unorm` texture reads), `L008` for 8-bit. C-01's harness
    /// established this recipe and C-03's probe has driven a real codec
    /// with it since.
    pub fn plane(samples: usize, rows: usize, bytes_per_sample: usize) -> Self {
        Self {
            width: samples,
            height: rows,
            bytes_per_element: bytes_per_sample,
            pixel_format: if bytes_per_sample == 2 {
                u32::from_be_bytes(*b"L016")
            } else {
                u32::from_be_bytes(*b"L008")
            },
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

/// Three per-plane surfaces — a planar frame on the GPU.
///
/// **ADR 0025's addendum, and the reason it was written.** The surface
/// that ADR shipped is one linear buffer of packed wire bytes, which is
/// right for the -20 path it generalized and which a planar codec can
/// never take: `codec-plugin.md` ruling 5 makes platform surfaces
/// per-plane, and one packed blob cannot fill three handles. So the coded
/// path allocates this instead, and [`handles`](Self::handles) is exactly
/// what `surfaces[3]` wants.
///
/// Three separate `IOSurface`s rather than one surface with three planes —
/// the addendum leaves the choice to the implementer and says the ABI sees
/// three handles either way. Three separates because the ABI hands over
/// three independent handles regardless, a plane's texture wrap is the
/// same call either way, and the multi-plane form would add a plane-index
/// convention to every site that touches one for no property this path
/// needs. Nothing here forecloses the other choice: it is behind
/// [`handles`](Self::handles).
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct PlanarSurfaces {
    planes: [Surface; 3],
}

#[cfg(target_os = "macos")]
impl PlanarSurfaces {
    /// Allocate three planes, each described by its own [`SurfaceDesc`].
    ///
    /// Per-plane descriptions rather than a raster and a chroma structure,
    /// because this crate is the platform layer: what makes three planes a
    /// 4:2:2 frame is `st2110-core`'s business, and a surface crate that
    /// knew about chroma siting would be the wrong shape.
    pub fn new(descs: [SurfaceDesc; 3]) -> Result<Self, SurfaceError> {
        let planes = [
            Surface::new(descs[0])?,
            Surface::new(descs[1])?,
            Surface::new(descs[2])?,
        ];
        Ok(Self { planes })
    }

    /// The three planes.
    pub fn planes(&self) -> &[Surface; 3] {
        &self.planes
    }

    /// The three planes, mutably — what a host filling them needs.
    pub fn planes_mut(&mut self) -> &mut [Surface; 3] {
        &mut self.planes
    }

    /// One plane.
    pub fn plane(&self, index: usize) -> &Surface {
        &self.planes[index]
    }

    /// The three `IOSurfaceRef`s, borrowed — what goes into the codec
    /// ABI's `surfaces[3]`.
    ///
    /// Borrowed and not retained, which is the ABI's own rule: a surface
    /// is lent for the duration of a call, and a plugin that wants one
    /// longer retains it itself.
    pub fn handles(&self) -> [*mut std::ffi::c_void; 3] {
        [
            self.planes[0].as_ptr(),
            self.planes[1].as_ptr(),
            self.planes[2].as_ptr(),
        ]
    }

    /// Bytes per row the system actually gave each plane.
    ///
    /// Asked rather than assumed: `IOSurface` may pad a row beyond
    /// `samples * bytes_per_sample`, and a converter writing at the
    /// unpadded stride into a padded surface would shear the picture one
    /// row at a time. `st2110-core`'s converters take a stride per plane
    /// for exactly this reason.
    pub fn strides(&self) -> [usize; 3] {
        [
            self.planes[0].bytes_per_row(),
            self.planes[1].bytes_per_row(),
            self.planes[2].bytes_per_row(),
        ]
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

    #[cfg(target_os = "macos")]
    #[test]
    fn a_plane_pads_its_rows_for_metal_and_a_linear_blob_does_not() {
        // The distinction MV-02 found on hardware: Metal asserts (and
        // aborts — there is no error to return) unless an IOSurface
        // texture's bytesPerRow is a multiple of 16, and a 66-sample
        // plane of 16-bit samples is 132 bytes. A plane exists to be
        // wrapped as a texture, so it pads; a linear blob is the -20
        // path's frame and must stay exactly its own size.
        let plane = Surface::new(SurfaceDesc::plane(66, 20, 2)).expect("a plane allocates");
        assert_eq!(plane.bytes_per_row(), 144, "132 rounded up to 16 bytes");
        assert!(plane.bytes_per_row().is_multiple_of(16));
        assert_eq!(plane.len(), 144 * 20);

        // A raster that was already aligned is not moved: 1920 samples of
        // 16 bits is 3840 bytes, which is why broadcast geometries never
        // found this.
        let broadcast = Surface::new(SurfaceDesc::plane(1920, 4, 2)).expect("a plane allocates");
        assert_eq!(broadcast.bytes_per_row(), 3840);

        let linear = Surface::new(SurfaceDesc::linear(1001)).expect("a blob allocates");
        assert_eq!(
            linear.len(),
            1001,
            "a -20 frame's surface is the frame's own size, unpadded"
        );
    }

    #[test]
    fn a_plane_description_is_an_image_not_a_blob() {
        // The difference from `linear`, and the reason the addendum exists:
        // a plane is wrapped as a texture, so it has to say how wide it is
        // in *samples* and how big an element is.
        let desc = SurfaceDesc::plane(960, 1080, 2);
        assert_eq!(desc.width, 960, "samples, not bytes");
        assert_eq!(desc.height, 1080);
        assert_eq!(desc.bytes_per_element, 2);
        assert_eq!(desc.bytes(), 960 * 1080 * 2);
        assert_eq!(
            desc.pixel_format,
            u32::from_be_bytes(*b"L016"),
            "16-bit samples are L016, which is what an R16Unorm wrap reads"
        );
        assert_eq!(
            SurfaceDesc::plane(1920, 1080, 1).pixel_format,
            u32::from_be_bytes(*b"L008")
        );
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
