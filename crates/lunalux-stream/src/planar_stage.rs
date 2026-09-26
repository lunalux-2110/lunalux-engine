//! The planar frame the coded path hands a codec, and the pgroup pass that
//! fills it.
//!
//! **Ruling 8: RFC 4175 pgroups never cross the codec boundary.** A frame
//! at that boundary is always planar samples, so something between
//! `FrameBuf` — whose internal currency is -20 wire bytes — and
//! `encode_begin` has to do the conversion. This is that something, and it
//! is deliberately one type used by both directions: the sender unpacks
//! into it and hands it over, the receiver hands it over and packs out of
//! it. One staging shape means one place where a stride can be wrong.
//!
//! # Why this is allocated once per session
//!
//! `packet-model.md`'s rule is no per-frame heap allocation in steady
//! state, and a planar 1080p frame is 8.3 MB — allocating one per frame
//! would be the single largest thing this path does. A stage is built when
//! a session starts, refused there if it cannot be, and reused for every
//! frame after.
//!
//! # Surfaces, and the one condition they need
//!
//! On Darwin the stage *can* be three `IOSurface`s (ADR 0025's addendum,
//! `lunalux_surface::PlanarSurfaces`), which is what lets a plugin take the
//! frame with no upload of its own: C-04 measured PyroWave encoding 1080p
//! at **1.77 ms through surfaces against 3.25 ms through host planes**.
//!
//! **It needs the codec to be configured for the chroma the frames are
//! in**, and today it is not. ADR 0026 decision 4 configures the codec
//! 4:4:4 and this engine's frames are 4:2:2, so ruling 1 has the plugin
//! converting internally — and a plugin handed a *surface* cannot do that
//! conversion without mapping it and passing over the pixels, which is
//! exactly the staging copy the surface path exists to avoid. PyroWave
//! says so by name rather than doing it, which is the right refusal and is
//! why this module asks before handing surfaces over.
//!
//! So the rule is: surfaces when `frame chroma == codec chroma`, host
//! planes otherwise. On the packed path that still means host planes —
//! this engine's `FrameBuf` frames are 4:2:2 and the codec is configured
//! 4:4:4 (ADR 0026 decision 4). **MV-02 is the caller that makes the
//! surface arm reachable**: its compositor renders 4:4:4 10-bit planar
//! directly into these surfaces, so frame chroma and codec chroma agree
//! and nothing converts anywhere. The condition is checked rather than
//! assumed because getting it wrong is a refused frame on every frame,
//! which is what it looked like before this rule existed.
//!
//! Off Darwin it is three host buffers and the same converter. Nothing
//! above this module knows which, which is the point.
//!
//! # What this is not
//!
//! It is not a GPU unpack. The conversion is a CPU pass and it is timed and
//! reported as its own number, never folded into encode time — an operator
//! comparing codecs should not be charged the engine's pixel format against
//! the codec's work. The producers this path exists for (MV-02's composed
//! frames, screen capture) have planar pixels already and hand surfaces
//! straight through: they take a stage from a [`crate::PlanarFramePool`],
//! write it themselves, and [`PlanarStage::unpack_from`] is never called on
//! it. That is the whole difference between the two producer entries.

use lunalux_codec_host::{FrameStorage, FrameStorageMut, Plane, PlaneMut};
use st2110_core::planar::{self, PlanarChroma, PlanarGeometry, PlanarPlane, PlanarPlaneMut};

use crate::error::StreamError;

// The sample width only ever describes a `SurfaceDesc`, and only the
// Darwin branch of `new` builds one.
#[cfg(target_os = "macos")]
use lunalux_surface::{PlanarSurfaces, Surface, SurfaceDesc};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use st2110_core::planar::PLANAR_BYTES_PER_SAMPLE;

#[cfg(target_os = "linux")]
use lunalux_surface::{DmaBufPlane, PlanarDmaBufs, SurfaceDesc as DmaBufDesc};

/// Three planes of full-range 16-bit samples, allocated once.
pub(crate) struct PlanarStage {
    geometry: PlanarGeometry,
    storage: Storage,
    /// Which of its pool's frames this is, or 0 for a stage that belongs
    /// to no pool (the coded sender's own staging frame). See
    /// [`crate::PlanarFrame::slot`] for what a producer does with it.
    slot: usize,
    /// Bytes between rows, per plane. On a surface these are what the
    /// system chose, which may exceed the unpadded row — asked rather than
    /// assumed, because writing at the ideal stride into a padded surface
    /// shears the picture one row at a time.
    strides: [usize; 3],
}

enum Storage {
    Host([Vec<u8>; 3]),
    #[cfg(target_os = "macos")]
    Surfaces(Box<PlanarSurfaces>),
    /// Three dma-bufs (LX-09): Linux's GPU-resident planes. Only
    /// [`PlanarStage::new_gpu_resident`] makes one — every stage this
    /// module made before LX-09 is exactly what it was.
    #[cfg(target_os = "linux")]
    DmaBufs(Box<PlanarDmaBufs>),
}

impl PlanarStage {
    /// Allocate a stage for this raster in this chroma structure.
    ///
    /// `chroma` is what the *samples in the stage* are — 4:2:2 for the
    /// pgroup path that unpacks into it, 4:4:4 for a producer that writes
    /// it directly. `codec_takes_this_chroma` says whether the codec is
    /// configured for that same structure. Only then are platform surfaces
    /// usable — see the module docs — and only then are they asked for.
    ///
    /// A system that refuses the surface allocation falls back to host
    /// buffers rather than failing the session: a machine under memory
    /// pressure should carry a stream more slowly, not refuse to carry it,
    /// and the fallback is the same converter writing the same samples. A
    /// caller for whom host planes would be a *lie* rather than a slower
    /// truth — MV-02, whose whole claim is that nothing stages — asks
    /// [`Self::is_surface`] and refuses for itself.
    pub(crate) fn new(
        width: u32,
        height: u32,
        chroma: PlanarChroma,
        codec_takes_this_chroma: bool,
    ) -> Result<Self, StreamError> {
        let geometry = PlanarGeometry::new(width, height, chroma).map_err(|_| {
            StreamError::InvalidFramePool {
                reason: "a raster that cannot be a planar frame",
            }
        })?;

        #[cfg(target_os = "macos")]
        if codec_takes_this_chroma {
            let samples = geometry.plane_samples();
            let rows = geometry.plane_rows();
            let descs = [
                SurfaceDesc::plane(samples[0], rows[0] as usize, PLANAR_BYTES_PER_SAMPLE),
                SurfaceDesc::plane(samples[1], rows[1] as usize, PLANAR_BYTES_PER_SAMPLE),
                SurfaceDesc::plane(samples[2], rows[2] as usize, PLANAR_BYTES_PER_SAMPLE),
            ];
            if let Ok(surfaces) = PlanarSurfaces::new(descs) {
                let strides = surfaces.strides();
                return Ok(Self {
                    geometry,
                    storage: Storage::Surfaces(Box::new(surfaces)),
                    slot: 0,
                    strides,
                });
            }
        }

        #[cfg(not(target_os = "macos"))]
        let _ = codec_takes_this_chroma;

        let bytes = geometry.plane_bytes();
        Ok(Self {
            geometry,
            storage: Storage::Host([
                vec![0u8; bytes[0]],
                vec![0u8; bytes[1]],
                vec![0u8; bytes[2]],
            ]),
            slot: 0,
            strides: geometry.plane_strides(),
        })
    }

    /// Allocate a stage whose planes live on the GPU, or say why not.
    ///
    /// **LX-09's receive side.** A decoder writing a frame a GPU consumer
    /// will display should write it where that consumer can read it, not
    /// into host memory the consumer then uploads again. So this never
    /// falls back to host buffers: a caller that asked for GPU planes and
    /// got host ones would be staging while believing it was not — the
    /// lie MV-02's acceptance exists to catch. `IOSurface`s on Darwin,
    /// dma-bufs on Linux, a named refusal anywhere else.
    ///
    /// The chroma is the codec's own: a plugin cannot convert chroma into
    /// a surface without the staging copy this exists to avoid, so the
    /// caller asks for the structure the codec produces.
    pub(crate) fn new_gpu_resident(
        width: u32,
        height: u32,
        chroma: PlanarChroma,
    ) -> Result<Self, StreamError> {
        #[cfg(target_os = "macos")]
        {
            let stage = Self::new(width, height, chroma, true)?;
            if stage.is_surface() {
                return Ok(stage);
            }
            Err(StreamError::GpuFrames {
                reason: "the system would not allocate IOSurfaces for this raster".to_string(),
            })
        }
        #[cfg(target_os = "linux")]
        {
            let geometry = PlanarGeometry::new(width, height, chroma).map_err(|_| {
                StreamError::InvalidFramePool {
                    reason: "a raster that cannot be a planar frame",
                }
            })?;
            let samples = geometry.plane_samples();
            let rows = geometry.plane_rows();
            let descs = [0, 1, 2]
                .map(|i| DmaBufDesc::plane(samples[i], rows[i] as usize, PLANAR_BYTES_PER_SAMPLE));
            let planes = PlanarDmaBufs::new(descs).map_err(|e| StreamError::GpuFrames {
                reason: format!("no dma-buf planes on this machine: {e}"),
            })?;
            let strides = planes.strides();
            Ok(Self {
                geometry,
                storage: Storage::DmaBufs(Box::new(planes)),
                slot: 0,
                strides,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (width, height, chroma);
            Err(StreamError::GpuFrames {
                reason: "this platform has no GPU-shareable frame kind".to_string(),
            })
        }
    }

    /// Bytes in all three planes at the strides this stage actually has.
    ///
    /// What a codec handed this frame could emit at worst, which is what
    /// the sender's coded scratch is sized from. Computed from the real
    /// strides rather than the ideal ones, because a padded surface is
    /// bigger than the arithmetic says.
    pub(crate) fn total_bytes(&self) -> usize {
        let rows = self.geometry.plane_rows();
        self.strides
            .iter()
            .zip(rows)
            .map(|(stride, rows)| stride * rows as usize)
            .sum()
    }

    /// This stage's raster and chroma structure.
    pub(crate) fn geometry(&self) -> PlanarGeometry {
        self.geometry
    }

    /// Which of its pool's frames this is.
    pub(crate) fn slot(&self) -> usize {
        self.slot
    }

    /// Told once, by the pool that allocated it.
    pub(crate) fn set_slot(&mut self, slot: usize) {
        self.slot = slot;
    }

    /// Hand the three planes to `fill` as byte slices, with their strides.
    ///
    /// The CPU door onto a planar frame — what a test uses, what a
    /// host-buffer pool off Darwin is written through, and deliberately
    /// **not** what the GPU producer this entry exists for uses: mapping a
    /// surface for CPU access is precisely the staging the surface path
    /// avoids, so MV-02 never calls this. A surface is mapped for the
    /// duration of the call and unmapped before it returns, so nothing
    /// holds the CPU lock while a plugin reads the surface on the GPU.
    pub(crate) fn write_bytes(&mut self, fill: impl FnOnce(&mut [&mut [u8]; 3], [usize; 3])) {
        let strides = self.strides;
        match &mut self.storage {
            Storage::Host(planes) => {
                let [y, cb, cr] = planes;
                let mut views: [&mut [u8]; 3] = [y, cb, cr];
                fill(&mut views, strides);
            }
            #[cfg(target_os = "macos")]
            Storage::Surfaces(surfaces) => {
                let [y, cb, cr] = surfaces.planes_mut();
                let (Ok(mut y), Ok(mut cb), Ok(mut cr)) = (y.map_mut(), cb.map_mut(), cr.map_mut())
                else {
                    return;
                };
                let mut views: [&mut [u8]; 3] = [&mut y, &mut cb, &mut cr];
                fill(&mut views, strides);
            }
            #[cfg(target_os = "linux")]
            Storage::DmaBufs(planes) => {
                // Through host memory and the allocating device's queue:
                // this door is the CPU's, and a GPU plane has no CPU
                // mapping. Tightly packed rows, which is what the strides
                // handed to `fill` say.
                let planes = planes.planes();
                let mut bufs = planes.each_ref().map(|p| vec![0u8; p.desc().bytes()]);
                let tight = planes.each_ref().map(tight_stride);
                {
                    let [y, cb, cr] = &mut bufs;
                    let mut views: [&mut [u8]; 3] = [y, cb, cr];
                    fill(&mut views, tight);
                }
                for (plane, buf) in planes.iter().zip(&bufs) {
                    let _ = plane.write(buf);
                }
            }
        }
    }

    /// Hand the three planes to `read` as byte slices, with their
    /// strides. Returns whether it ran.
    ///
    /// The mirror of [`write_bytes`](Self::write_bytes), and the readback
    /// door MV-06 needs: a wall composed on the GPU into these planes has
    /// to reach host memory before it can be packed into pgroups for an
    /// ordinary ST 2110-20 sender. That is a staging copy, deliberately —
    /// the -20 wire format cannot be produced any other way — and it is
    /// the one path in this crate allowed to make one. The compressed
    /// re-send beside it still never calls this, which is what keeps
    /// MV-02's zero-staging claim true while this exists.
    ///
    /// **False means the surface would not map**, which is a black frame
    /// rather than a slow one, so a caller counts it rather than ignoring
    /// it. The lock is held only for the call, as `write_bytes` holds it,
    /// so nothing keeps the CPU lock while the GPU writes the next wall.
    pub(crate) fn read_bytes(&self, read: impl FnOnce(&[&[u8]; 3], [usize; 3])) -> bool {
        let strides = self.strides;
        match &self.storage {
            Storage::Host(planes) => {
                let [y, cb, cr] = planes;
                let views: [&[u8]; 3] = [y, cb, cr];
                read(&views, strides);
                true
            }
            #[cfg(target_os = "macos")]
            Storage::Surfaces(surfaces) => {
                let [y, cb, cr] = surfaces.planes();
                let (Ok(y), Ok(cb), Ok(cr)) = (y.map(), cb.map(), cr.map()) else {
                    return false;
                };
                let views: [&[u8]; 3] = [&y, &cb, &cr];
                read(&views, strides);
                true
            }
            #[cfg(target_os = "linux")]
            Storage::DmaBufs(planes) => {
                // The diagnostic readback (a PNG, a test): a staging copy
                // through the allocating device, tightly packed.
                let planes = planes.planes();
                let (Ok(y), Ok(cb), Ok(cr)) =
                    (planes[0].read(), planes[1].read(), planes[2].read())
                else {
                    return false;
                };
                let _ = strides;
                let views: [&[u8]; 3] = [&y, &cb, &cr];
                read(&views, planes.each_ref().map(tight_stride));
                true
            }
        }
    }

    /// Bytes between rows, per plane — what the system actually gave, not
    /// what the arithmetic wanted. A producer writing these planes on the
    /// GPU needs them for the same reason the CPU converter does.
    pub(crate) fn strides(&self) -> [usize; 3] {
        self.strides
    }

    /// The three platform surfaces behind this stage, or `None` when it is
    /// host buffers.
    ///
    /// What a GPU producer wraps as textures. Borrowed, never retained —
    /// the same rule the codec ABI states for `surfaces[3]`.
    #[cfg(target_os = "macos")]
    pub(crate) fn surfaces(&self) -> Option<&PlanarSurfaces> {
        match &self.storage {
            Storage::Host(_) => None,
            Storage::Surfaces(surfaces) => Some(surfaces),
        }
    }

    /// The three dma-bufs behind this stage, or `None` when it is not a
    /// GPU-resident one. Borrowed, never retained — an importer that keeps
    /// one duplicates the descriptor.
    #[cfg(target_os = "linux")]
    pub(crate) fn dmabufs(&self) -> Option<&[DmaBufPlane; 3]> {
        match &self.storage {
            Storage::Host(_) => None,
            Storage::DmaBufs(planes) => Some(planes.planes()),
        }
    }

    /// Whether this stage's planes are platform surfaces.
    ///
    /// Reported in stats and asserted in tests: "the codec got surfaces" is
    /// a claim worth being able to check rather than assume.
    pub(crate) fn is_surface(&self) -> bool {
        match &self.storage {
            Storage::Host(_) => false,
            #[cfg(target_os = "macos")]
            Storage::Surfaces(_) => true,
            #[cfg(target_os = "linux")]
            Storage::DmaBufs(_) => true,
        }
    }

    /// Fill the stage from a packed pgroup frame.
    ///
    /// The ruling-8 pass. Returns false when the packed frame is not the
    /// size this stage's raster implies, which is a caller mistake rather
    /// than a stream condition and is counted as an encode refusal.
    pub(crate) fn unpack_from(&mut self, packed: &[u8]) -> bool {
        // Pgroups are 4:2:2 and nothing else. A 4:4:4 stage belongs to a
        // producer that writes its own samples, and filling one from the
        // wire would mean inventing chroma this module has no business
        // inventing — so it is refused here rather than half-written.
        if self.geometry.chroma != PlanarChroma::Yuv422 {
            return false;
        }
        let (width, height) = (self.geometry.width, self.geometry.height);
        let strides = self.strides;

        match &mut self.storage {
            Storage::Host(planes) => {
                let [y, cb, cr] = planes;
                let mut out = [
                    PlanarPlaneMut {
                        data: y,
                        stride: strides[0],
                    },
                    PlanarPlaneMut {
                        data: cb,
                        stride: strides[1],
                    },
                    PlanarPlaneMut {
                        data: cr,
                        stride: strides[2],
                    },
                ];
                planar::unpack_to_planar(packed, width, height, &mut out).is_ok()
            }
            #[cfg(target_os = "macos")]
            Storage::Surfaces(surfaces) => {
                // Mapped for the conversion and unmapped before the frame
                // goes anywhere: the CPU lock is for this write only, and a
                // plugin reading the surface on the GPU must not find it
                // held. The maps drop at the end of this block, which is
                // before `storage()` can be called.
                let [y, cb, cr] = surfaces.planes_mut();
                let (Ok(mut y), Ok(mut cb), Ok(mut cr)) = (y.map_mut(), cb.map_mut(), cr.map_mut())
                else {
                    return false;
                };
                let mut out = [
                    PlanarPlaneMut {
                        data: &mut y,
                        stride: strides[0],
                    },
                    PlanarPlaneMut {
                        data: &mut cb,
                        stride: strides[1],
                    },
                    PlanarPlaneMut {
                        data: &mut cr,
                        stride: strides[2],
                    },
                ];
                planar::unpack_to_planar(packed, width, height, &mut out).is_ok()
            }
            // A GPU-resident stage is filled on the GPU by whoever made it
            // for that (LX-09's decoder); never by the CPU pgroup pass.
            #[cfg(target_os = "linux")]
            Storage::DmaBufs(_) => false,
        }
    }

    /// Write the stage back out as a packed pgroup frame.
    ///
    /// The receiver's edge: a decoder fills this stage with samples, and
    /// everything downstream of the coded session speaks -20 wire bytes.
    pub(crate) fn pack_into(&self, packed: &mut [u8]) -> bool {
        if self.geometry.chroma != PlanarChroma::Yuv422 {
            return false;
        }
        let (width, height) = (self.geometry.width, self.geometry.height);
        let strides = self.strides;

        match &self.storage {
            Storage::Host(planes) => {
                let planes = [
                    PlanarPlane {
                        data: &planes[0],
                        stride: strides[0],
                    },
                    PlanarPlane {
                        data: &planes[1],
                        stride: strides[1],
                    },
                    PlanarPlane {
                        data: &planes[2],
                        stride: strides[2],
                    },
                ];
                planar::pack_from_planar(&planes, width, height, packed).is_ok()
            }
            #[cfg(target_os = "macos")]
            Storage::Surfaces(surfaces) => {
                let [y, cb, cr] = surfaces.planes();
                let (Ok(y), Ok(cb), Ok(cr)) = (y.map(), cb.map(), cr.map()) else {
                    return false;
                };
                let planes = [
                    PlanarPlane {
                        data: &y,
                        stride: strides[0],
                    },
                    PlanarPlane {
                        data: &cb,
                        stride: strides[1],
                    },
                    PlanarPlane {
                        data: &cr,
                        stride: strides[2],
                    },
                ];
                planar::pack_from_planar(&planes, width, height, packed).is_ok()
            }
            // Packing one would be the readback this stage exists to avoid.
            #[cfg(target_os = "linux")]
            Storage::DmaBufs(_) => false,
        }
    }

    /// The three planes as the codec sees them, for reading.
    ///
    /// The borrow is the whole reason this returns a helper rather than a
    /// `FrameStorage` directly: `FrameStorage::Surfaces` holds a slice of
    /// references, which has to live somewhere the caller owns for as long
    /// as the frame does.
    pub(crate) fn read_view(&self) -> StageView<'_> {
        match &self.storage {
            Storage::Host(planes) => StageView::Host([
                Plane {
                    data: &planes[0],
                    stride: self.strides[0],
                },
                Plane {
                    data: &planes[1],
                    stride: self.strides[1],
                },
                Plane {
                    data: &planes[2],
                    stride: self.strides[2],
                },
            ]),
            #[cfg(target_os = "macos")]
            Storage::Surfaces(surfaces) => {
                let [y, cb, cr] = surfaces.planes();
                StageView::Surfaces([y, cb, cr])
            }
            #[cfg(target_os = "linux")]
            Storage::DmaBufs(planes) => {
                let [y, cb, cr] = planes.planes();
                StageView::DmaBufs([y, cb, cr])
            }
        }
    }

    /// The three planes as the codec sees them, for writing.
    pub(crate) fn write_view(&mut self) -> StageViewMut<'_> {
        let strides = self.strides;
        match &mut self.storage {
            Storage::Host(planes) => {
                let [y, cb, cr] = planes;
                StageViewMut::Host([
                    PlaneMut {
                        data: y,
                        stride: strides[0],
                    },
                    PlaneMut {
                        data: cb,
                        stride: strides[1],
                    },
                    PlaneMut {
                        data: cr,
                        stride: strides[2],
                    },
                ])
            }
            #[cfg(target_os = "macos")]
            Storage::Surfaces(surfaces) => {
                let [y, cb, cr] = surfaces.planes_mut();
                StageViewMut::Surfaces([y, cb, cr])
            }
            #[cfg(target_os = "linux")]
            Storage::DmaBufs(planes) => {
                let [y, cb, cr] = planes.planes();
                StageViewMut::DmaBufs([y, cb, cr])
            }
        }
    }
}

/// Bytes in one tightly packed row of a GPU plane — what the diagnostic
/// doors hand their callers, since the plane's own pitch is the GPU's.
#[cfg(target_os = "linux")]
fn tight_stride(plane: &DmaBufPlane) -> usize {
    let desc = plane.desc();
    desc.width * desc.bytes_per_element
}

/// A stage borrowed for reading, holding whatever the frame needs to borrow.
pub(crate) enum StageView<'a> {
    Host([Plane<'a>; 3]),
    #[cfg(target_os = "macos")]
    Surfaces([&'a Surface; 3]),
    #[cfg(target_os = "linux")]
    DmaBufs([&'a DmaBufPlane; 3]),
}

impl<'a> StageView<'a> {
    /// The frame storage a codec is handed.
    pub(crate) fn storage(&'a self) -> FrameStorage<'a> {
        match self {
            StageView::Host(planes) => FrameStorage::HostPlanes(planes),
            #[cfg(target_os = "macos")]
            StageView::Surfaces(surfaces) => FrameStorage::Surfaces(surfaces),
            #[cfg(target_os = "linux")]
            StageView::DmaBufs(planes) => FrameStorage::DmaBufs(planes),
        }
    }
}

/// A stage borrowed for writing.
pub(crate) enum StageViewMut<'a> {
    Host([PlaneMut<'a>; 3]),
    #[cfg(target_os = "macos")]
    Surfaces([&'a mut Surface; 3]),
    /// Shared references: a dma-buf is written by the GPU, not through
    /// Rust's `&mut`, and the stage owning it is what is borrowed mutably.
    #[cfg(target_os = "linux")]
    DmaBufs([&'a DmaBufPlane; 3]),
}

impl<'a> StageViewMut<'a> {
    /// The frame storage a decoder writes into.
    pub(crate) fn storage(&'a mut self) -> FrameStorageMut<'a> {
        match self {
            StageViewMut::Host(planes) => FrameStorageMut::HostPlanes(planes),
            #[cfg(target_os = "macos")]
            StageViewMut::Surfaces(surfaces) => FrameStorageMut::Surfaces(surfaces),
            #[cfg(target_os = "linux")]
            StageViewMut::DmaBufs(planes) => FrameStorageMut::DmaBufs(planes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::pgroup::{self, PixelGroup, PGROUP_BYTES};

    fn packed_frame(width: u32, height: u32) -> Vec<u8> {
        let groups = (width / 2) as usize;
        let mut out = vec![0u8; groups * PGROUP_BYTES * height as usize];
        let mut row = vec![PixelGroup::default(); groups];
        for y in 0..height as usize {
            for (g, pg) in row.iter_mut().enumerate() {
                *pg = PixelGroup {
                    cb: ((g * 3 + y) % 1024) as u16,
                    y0: ((g * 5 + y * 7) % 1024) as u16,
                    cr: ((g * 11 + y * 2) % 1024) as u16,
                    y1: ((g * 13 + y * 3) % 1024) as u16,
                };
            }
            let start = y * groups * PGROUP_BYTES;
            pgroup::pack(&row, &mut out[start..start + groups * PGROUP_BYTES]).expect("packs");
        }
        out
    }

    #[test]
    fn a_frame_survives_the_stage_in_both_directions() {
        // The property the whole coded path rests on: the engine's own
        // conversion is lossless, so any error the meet reports is the
        // codec's and not the pixel format's.
        let (width, height) = (64u32, 8u32);
        let packed = packed_frame(width, height);
        let mut stage =
            PlanarStage::new(width, height, PlanarChroma::Yuv422, true).expect("a stage allocates");

        assert!(stage.unpack_from(&packed), "unpacks");
        let mut back = vec![0u8; packed.len()];
        assert!(stage.pack_into(&mut back), "packs");
        assert_eq!(back, packed, "the stage round trips exactly");
    }

    #[test]
    fn a_packed_frame_of_the_wrong_size_is_refused_rather_than_read_past() {
        let mut stage =
            PlanarStage::new(64, 8, PlanarChroma::Yuv422, true).expect("a stage allocates");
        let short = vec![0u8; 10];
        assert!(!stage.unpack_from(&short), "a short frame is refused");
    }

    #[test]
    fn the_view_a_codec_gets_is_three_planes_never_one() {
        // Ruling 8's actual claim, asserted on the type the codec sees: it
        // is never handed a single packed plane again, because the stage
        // has no way to express one.
        let stage =
            PlanarStage::new(64, 8, PlanarChroma::Yuv422, false).expect("a stage allocates");
        let view = stage.read_view();
        match view.storage() {
            FrameStorage::HostPlanes(planes) => assert_eq!(planes.len(), 3),
            #[cfg(target_os = "macos")]
            FrameStorage::Surfaces(surfaces) => assert_eq!(surfaces.len(), 3),
            #[cfg(target_os = "linux")]
            FrameStorage::DmaBufs(planes) => assert_eq!(planes.len(), 3),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn surfaces_only_when_the_codec_takes_the_chroma_the_frames_are_in() {
        // The condition the module docs give, asserted both ways. Handing
        // a 4:2:2 surface to a codec configured 4:4:4 is refused by the
        // plugin — correctly, because converting one would cost the very
        // staging copy the surface path exists to avoid — and that refusal
        // arrives once per frame, forever, if this rule is wrong.
        let matched =
            PlanarStage::new(1920, 1080, PlanarChroma::Yuv422, true).expect("a stage allocates");
        assert!(
            matched.is_surface(),
            "a codec that takes these frames gets IOSurfaces (ADR 0025's addendum)"
        );

        let converting =
            PlanarStage::new(1920, 1080, PlanarChroma::Yuv422, false).expect("a stage allocates");
        assert!(
            !converting.is_surface(),
            "a codec that must convert gets host planes it can convert from"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_padded_surface_stride_still_round_trips() {
        // A raster whose row is unlikely to be the system's preferred
        // alignment, so the surface's own stride is what the converter has
        // to honour. If it wrote at the ideal stride instead, the picture
        // would shear and this comparison would catch it.
        let (width, height) = (66u32, 5u32);
        let packed = packed_frame(width, height);
        let mut stage =
            PlanarStage::new(width, height, PlanarChroma::Yuv422, true).expect("a stage allocates");
        assert!(stage.unpack_from(&packed));
        let mut back = vec![0u8; packed.len()];
        assert!(stage.pack_into(&mut back));
        assert_eq!(back, packed);
    }
}
