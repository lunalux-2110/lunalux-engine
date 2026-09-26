//! The planar producer entry: `acquire()` → fill three planes → `submit()`.
//!
//! **This is the producer C-05 said did not exist yet.** That session built
//! [`crate::planar_stage::PlanarStage`] — three planes, host buffers or
//! `IOSurface`s, allocated once — and used it in one direction only: the
//! coded sender unpacks a packed `FrameBuf` into it before `encode_begin`,
//! because `FrameBuf`'s internal currency is ST 2110-20 wire bytes and
//! ruling 8 says pgroups never cross the codec boundary. C-05 deliberately
//! built no planar `FrameBuf` variant, and gave the reason: `FrameBuf` is
//! `Deref<Target = [u8]>`, which three planes cannot honestly satisfy, and
//! there was nothing to fill one with.
//!
//! MV-02 is the thing to fill one with. A GPU compositor emits whatever
//! format it is asked for, so the multiviewer's wall is rendered as 4:4:4
//! 10-bit planar straight into these surfaces — and then *nothing
//! converts anywhere*: frame chroma equals codec chroma (ADR 0026 decision
//! 4 configures the codec 4:4:4), so the surface arm of `PlanarStage`
//! engages, the plugin takes the `IOSurface`s it was handed, and the
//! ruling-8 unpack pass this path pays on the packed side costs zero
//! because it is never run.
//!
//! # Why a pool, and why the slot is public
//!
//! `packet-model.md`'s rule is no per-frame allocation in steady state,
//! and a planar 1080p 4:4:4 frame is 12.4 MB — allocating one per frame
//! would be the largest thing this path does. So frames come from a fixed
//! set allocated when the session starts, exactly like [`crate::FramePool`]
//! before it, and dropping one returns it.
//!
//! What is different from the host-bytes pool is that a *GPU* producer
//! cannot treat one frame as interchangeable with another: wrapping an
//! `IOSurface` as a texture is a real allocation the producer must not do
//! per frame either. So a frame carries [`PlanarFrame::slot`] — a small
//! stable index, the same one for the same three surfaces for the pool's
//! whole life — and a producer keeps its textures in a side table keyed on
//! it. That is the only thing this API knows about GPUs, and it is one
//! integer.
//!
//! # The seam does not move (invariant 2)
//!
//! `acquire()`/`submit()` in, frames out, the producer side still dumb:
//! it fills pixels and hands them over, and it learns nothing about
//! codecs, packetization or the wire. What changed is the *shape* of what
//! it fills — three planes instead of one buffer — which is what a
//! producer whose pixels are planar already has. Every existing producer
//! is untouched, in code and in behaviour, which is ADR 0025's rule
//! restated one type further along.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use st2110_core::planar::{PlanarChroma, PlanarGeometry};

use crate::error::StreamError;
use crate::planar_stage::PlanarStage;

/// How many frames a planar sender's pool holds unless a caller says
/// otherwise.
///
/// Three: one the codec is reading, one the producer is writing, and one
/// in the queue between them. Two would work and would stall the producer
/// on every frame the encoder had not finished with; more would cost
/// 12.4 MB each to buy latency nobody asked for.
pub const DEFAULT_PLANAR_POOL_FRAMES: usize = 3;

/// The shared free list. Separate from the handle so that a frame can
/// return itself after the pool handle has been dropped — a session torn
/// down while a producer still holds a frame must not leave that frame
/// pointing at freed memory.
struct Shared {
    /// Stages not currently held by anyone, in no particular order.
    free: Mutex<Vec<PlanarStage>>,
    /// How many of the pool's frames are out. Read by a producer that
    /// wants to know whether it is ahead of the encoder.
    out: AtomicUsize,
    geometry: PlanarGeometry,
    surfaces: bool,
    frames: usize,
}

/// A fixed set of planar frames a producer draws from.
///
/// Cheap to clone — every clone is the same pool.
#[derive(Clone)]
pub struct PlanarFramePool {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for PlanarFramePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanarFramePool")
            .field("frames", &self.shared.frames)
            .field("width", &self.shared.geometry.width)
            .field("height", &self.shared.geometry.height)
            .field("chroma", &self.shared.geometry.chroma)
            .field("surfaces", &self.shared.surfaces)
            .field("out", &self.shared.out.load(Ordering::Relaxed))
            .finish()
    }
}

impl PlanarFramePool {
    /// Allocate `frames` planar frames of this raster and chroma.
    ///
    /// `codec_takes_this_chroma` is passed straight through to each
    /// [`PlanarStage`]: platform surfaces are asked for only when the
    /// codec is configured for the chroma these frames are in, because a
    /// plugin handed a surface it must convert would have to map it and
    /// pass over the pixels — the staging copy the surface path exists to
    /// avoid. See `planar_stage`'s module docs for the whole argument.
    ///
    /// **Every frame is allocated here or none is.** A pool that came back
    /// half the size it was asked for would stall a producer at a rate
    /// nothing could explain from the outside.
    pub fn new(
        width: u32,
        height: u32,
        chroma: PlanarChroma,
        codec_takes_this_chroma: bool,
        frames: usize,
    ) -> Result<Self, StreamError> {
        if frames == 0 {
            return Err(StreamError::InvalidFramePool {
                reason: "a frame pool of no frames",
            });
        }
        let mut stages = Vec::with_capacity(frames);
        for slot in 0..frames {
            let mut stage = PlanarStage::new(width, height, chroma, codec_takes_this_chroma)?;
            stage.set_slot(slot);
            stages.push(stage);
        }
        // Asked of the stages rather than assumed from the argument: the
        // system can refuse a surface allocation, and a pool that says it
        // has surfaces when it has host buffers is exactly the silent lie
        // MV-02's acceptance exists to catch.
        let surfaces = stages.iter().all(|stage| stage.is_surface());
        let geometry = stages[0].geometry();
        Ok(Self {
            shared: Arc::new(Shared {
                free: Mutex::new(stages),
                out: AtomicUsize::new(0),
                geometry,
                surfaces,
                frames,
            }),
        })
    }

    /// Allocate `frames` planar frames whose planes live on the GPU —
    /// `IOSurface`s on Darwin, dma-bufs on Linux — or refuse by name.
    ///
    /// **LX-09's receive-side pool.** A compressed receiver whose consumer
    /// takes GPU planes ([`crate::ConsumerFrames::Gpu`]) decodes into
    /// these, in the codec's own chroma, and hands them over as they are.
    /// Unlike [`new`](Self::new) this never falls back to host buffers:
    /// see [`PlanarStage::new_gpu_resident`] for why that would be a lie.
    pub fn gpu_resident(
        width: u32,
        height: u32,
        chroma: PlanarChroma,
        frames: usize,
    ) -> Result<Self, StreamError> {
        if frames == 0 {
            return Err(StreamError::InvalidFramePool {
                reason: "a frame pool of no frames",
            });
        }
        let mut stages = Vec::with_capacity(frames);
        for slot in 0..frames {
            let mut stage = PlanarStage::new_gpu_resident(width, height, chroma)?;
            stage.set_slot(slot);
            stages.push(stage);
        }
        let geometry = stages[0].geometry();
        Ok(Self {
            shared: Arc::new(Shared {
                free: Mutex::new(stages),
                out: AtomicUsize::new(0),
                geometry,
                surfaces: true,
                frames,
            }),
        })
    }

    /// Take a frame to fill, or `None` if every one is out.
    ///
    /// Never blocks. A producer that gets `None` is ahead of the encoder
    /// and should skip this frame rather than wait — the same policy every
    /// other producer in this engine has.
    pub fn acquire(&self) -> Option<PlanarFrame> {
        let stage = self.lock().pop()?;
        self.shared.out.fetch_add(1, Ordering::Relaxed);
        Some(PlanarFrame {
            stage: Some(stage),
            shared: Arc::clone(&self.shared),
        })
    }

    /// Whether these frames are platform surfaces rather than host
    /// buffers.
    ///
    /// The claim MV-02's acceptance turns into an assertion: a wall whose
    /// frames are host planes is a wall that is staging, and staging is
    /// the thing this whole path exists not to do. A caller for which that
    /// is a failure rather than a slower success asks here and refuses.
    pub fn is_surface(&self) -> bool {
        self.shared.surfaces
    }

    /// The raster and chroma structure of every frame in this pool.
    pub fn geometry(&self) -> PlanarGeometry {
        self.shared.geometry
    }

    /// How many frames this pool holds in total — the number of distinct
    /// [`PlanarFrame::slot`] values a producer will ever see.
    pub fn frames(&self) -> usize {
        self.shared.frames
    }

    /// How many frames are out right now.
    pub fn outstanding(&self) -> usize {
        self.shared.out.load(Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<PlanarStage>> {
        // Poisoning ignored for `FramePool`'s reason: what is behind the
        // lock is a list of buffers, and a producer that panicked holding
        // one has left no invariant half-applied.
        self.shared
            .free
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One planar frame, owned by whoever holds it. Dropping it returns it to
/// its pool.
pub struct PlanarFrame {
    /// `None` only during [`Drop`], which is what puts the stage back.
    stage: Option<PlanarStage>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for PlanarFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanarFrame")
            .field("slot", &self.slot())
            .field("surface", &self.is_surface())
            .finish()
    }
}

impl PlanarFrame {
    /// A stable small index identifying these three planes.
    ///
    /// Stable for the pool's whole life: the same three surfaces always
    /// come back as the same slot, so a GPU producer can wrap them as
    /// textures once and look the textures up here instead of allocating
    /// per frame. It is *not* a frame number and says nothing about
    /// order — a producer that wants to count frames counts them itself.
    pub fn slot(&self) -> usize {
        // The stage's own address, reduced to a small index by asking the
        // pool. Stored rather than computed would mean a second field to
        // keep in step with the box; this cannot disagree with anything.
        self.stage
            .as_ref()
            .map(|stage| stage.slot())
            .unwrap_or_default()
    }

    /// Whether this frame's planes are platform surfaces.
    pub fn is_surface(&self) -> bool {
        self.stage.as_ref().is_some_and(|stage| stage.is_surface())
    }

    /// The raster and chroma structure of this frame.
    pub fn geometry(&self) -> PlanarGeometry {
        self.shared.geometry
    }

    /// Bytes between rows, per plane — what the system gave, which a
    /// padded surface makes larger than the arithmetic says.
    pub fn strides(&self) -> [usize; 3] {
        self.stage
            .as_ref()
            .map(|stage| stage.strides())
            .unwrap_or([0; 3])
    }

    /// The three `IOSurfaceRef`s behind this frame, or `None` when it is
    /// host buffers.
    ///
    /// Borrowed for as long as this frame is held, never retained — the
    /// same rule `codec-plugin.md` states for `surfaces[3]`. A producer
    /// that wraps one as a texture must not outlive the frame.
    #[cfg(target_os = "macos")]
    pub fn surface_handles(&self) -> Option<[*mut std::ffi::c_void; 3]> {
        self.stage
            .as_ref()
            .and_then(|stage| stage.surfaces())
            .map(|surfaces| surfaces.handles())
    }

    /// The three dma-bufs behind this frame, or `None` when it is not a
    /// GPU-resident one (LX-09).
    ///
    /// What a Linux consumer imports — the viewer as `wgpu` textures,
    /// keyed on [`slot`](Self::slot) so each buffer is imported once for
    /// the pool's life. Borrowed for as long as this frame is held: an
    /// importer that keeps one duplicates the descriptor (a Vulkan import
    /// consumes the one it is given), and must not read the buffer after
    /// dropping the frame, because dropping it is what hands the planes
    /// back to the decoder.
    #[cfg(target_os = "linux")]
    pub fn dmabuf_planes(&self) -> Option<&[lunalux_surface::DmaBufPlane; 3]> {
        self.stage.as_ref().and_then(|stage| stage.dmabufs())
    }

    /// Bytes in all three planes at the strides these planes actually
    /// have.
    ///
    /// What a codec handed this frame could emit at worst, which is what
    /// the sender's coded scratch is sized from. Computed from the real
    /// strides rather than the ideal ones, because a padded surface is
    /// bigger than the arithmetic says.
    pub fn total_bytes(&self) -> usize {
        self.stage
            .as_ref()
            .map(|stage| stage.total_bytes())
            .unwrap_or(0)
    }

    /// The stage itself, for the session that encodes from it.
    pub(crate) fn stage(&self) -> &PlanarStage {
        self.stage.as_ref().expect("a live frame holds its stage")
    }

    /// The stage, for the session that decodes into it (LX-09).
    pub(crate) fn stage_mut(&mut self) -> &mut PlanarStage {
        self.stage.as_mut().expect("a live frame holds its stage")
    }

    /// Read the three planes on the CPU, with their strides. Returns
    /// whether it ran.
    ///
    /// **The readback MV-06's uncompressed re-send is built on.** A wall
    /// composed on the GPU lives in these planes; ST 2110-20 carries
    /// pgroups; so the -20 path maps the planes once a frame, converts and
    /// packs. That is a staging copy and it is the one this engine pays on
    /// purpose — see [`crate::PlanarFramePool`] and MV-02's re-send for
    /// the path that must never pay one. Held for the call only, so the
    /// compositor's next pass is not waiting on a CPU lock.
    ///
    /// `false` is a surface that would not map: a frame that is *absent*
    /// rather than slow, which a caller counts rather than sends.
    pub fn read_planes(&self, read: impl FnOnce(&[&[u8]; 3], [usize; 3])) -> bool {
        match self.stage.as_ref() {
            Some(stage) => stage.read_bytes(read),
            None => false,
        }
    }

    /// The planes as bytes, for a test or a CPU producer.
    ///
    /// Present because a host-buffer pool is still a legal pool — off
    /// Darwin it is the only one — and because the gate has to be able to
    /// drive this entry with no GPU in the picture at all.
    pub fn write_planes(&mut self, fill: impl FnOnce(&mut [&mut [u8]; 3], [usize; 3])) {
        if let Some(stage) = self.stage.as_mut() {
            stage.write_bytes(fill);
        }
    }
}

impl Drop for PlanarFrame {
    fn drop(&mut self) {
        if let Some(stage) = self.stage.take() {
            self.shared
                .free
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(stage);
            self.shared.out.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_producer_wrote_is_what_the_readback_reads() {
        // The claim MV-06's -20 re-send rests on, at the smallest scale
        // that can hold it: the planes handed back for reading are the
        // ones that were written, per plane and at the strides the
        // allocation really has. On Darwin these are `IOSurface`s and the
        // read goes through their CPU mapping; off it they are host
        // buffers and it is the same call.
        let pool = PlanarFramePool::new(8, 2, PlanarChroma::Yuv444, true, 1).expect("allocates");
        let mut frame = pool.acquire().expect("one");
        frame.write_planes(|planes, strides| {
            for (p, plane) in planes.iter_mut().enumerate() {
                for row in 0..2usize {
                    for x in 0..8usize {
                        let at = row * strides[p] + x * 2;
                        // A distinct value per plane, row and column, so a
                        // plane swap or an off-by-one row is a mismatch
                        // rather than a plausible picture.
                        let sample = (p * 1000 + row * 100 + x) as u16;
                        plane[at..at + 2].copy_from_slice(&sample.to_ne_bytes());
                    }
                }
            }
        });

        let mut seen = Vec::new();
        assert!(
            frame.read_planes(|planes, strides| {
                for (p, plane) in planes.iter().enumerate() {
                    for row in 0..2usize {
                        for x in 0..8usize {
                            let at = row * strides[p] + x * 2;
                            seen.push(u16::from_ne_bytes([plane[at], plane[at + 1]]));
                        }
                    }
                }
            }),
            "the planes would not map, so there was no wall to read"
        );

        let expected: Vec<u16> = (0..3)
            .flat_map(|p| {
                (0..2).flat_map(move |row| (0..8).map(move |x| (p * 1000 + row * 100 + x) as u16))
            })
            .collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn a_frame_returns_to_its_pool_when_it_is_dropped() {
        let pool = PlanarFramePool::new(64, 8, PlanarChroma::Yuv444, true, 2).expect("allocates");
        assert_eq!(pool.outstanding(), 0);

        let a = pool.acquire().expect("one");
        let b = pool.acquire().expect("two");
        assert_eq!(pool.outstanding(), 2);
        assert!(
            pool.acquire().is_none(),
            "a pool of two hands out two, and says no rather than allocating a third"
        );
        assert_ne!(a.slot(), b.slot(), "two live frames are two distinct slots");

        drop(a);
        assert_eq!(pool.outstanding(), 1);
        let c = pool.acquire().expect("the returned one comes back");
        assert_eq!(pool.outstanding(), 2);
        drop((b, c));
        assert_eq!(pool.outstanding(), 0);
    }

    #[test]
    fn a_slot_is_stable_across_acquisitions() {
        // The property a GPU producer's texture table rests on: hand a
        // frame back, take one again, and the slot still names the same
        // three planes. If slots were handed out in acquisition order
        // instead, a producer would eventually draw into a texture that
        // wrapped somebody else's surfaces — a wall showing last frame's
        // picture in one tile, which is exactly the class of bug nobody
        // reproduces on demand.
        let pool = PlanarFramePool::new(64, 8, PlanarChroma::Yuv444, true, 2).expect("allocates");
        let first = pool.acquire().expect("one");
        let slot = first.slot();
        let marker = 0xABCDu16;
        let mut first = first;
        first.write_planes(|planes, _| planes[0][..2].copy_from_slice(&marker.to_ne_bytes()));
        drop(first);

        let again = pool
            .acquire()
            .expect("the pool hands the same frame back out");
        assert_eq!(again.slot(), slot);
        assert!(again.slot() < pool.frames(), "a slot indexes the pool");
    }

    #[test]
    fn a_pool_of_no_frames_is_refused_rather_than_silently_empty() {
        assert!(PlanarFramePool::new(64, 8, PlanarChroma::Yuv444, true, 0).is_err());
    }

    #[test]
    fn four_four_four_frames_are_three_full_size_planes() {
        let pool = PlanarFramePool::new(64, 8, PlanarChroma::Yuv444, true, 1).expect("allocates");
        assert_eq!(pool.geometry().plane_samples(), [64, 64, 64]);
        let frame = pool.acquire().expect("one");
        for stride in frame.strides() {
            assert!(
                stride >= 64 * 2,
                "a full-width plane of 16-bit samples needs at least 128 bytes a row, got {stride}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_surface_pool_hands_out_three_distinct_handles_per_frame() {
        // Ruling 5 is per-plane surfaces, and the failure it guards
        // against is a frame that reports one handle three times: the
        // codec would encode luma as chroma and the picture would be
        // wrong in a way that still looks like a picture.
        let pool = PlanarFramePool::new(1920, 1080, PlanarChroma::Yuv444, true, 1)
            .expect("a stage allocates");
        assert!(pool.is_surface(), "a matched-chroma pool gets IOSurfaces");
        let frame = pool.acquire().expect("one");
        let handles = frame
            .surface_handles()
            .expect("a surface frame has handles");
        assert!(handles.iter().all(|handle| !handle.is_null()));
        assert_ne!(handles[0], handles[1]);
        assert_ne!(handles[1], handles[2]);
        assert_ne!(handles[0], handles[2]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_pool_the_codec_would_have_to_convert_gets_host_planes_and_says_so() {
        // The other half of `planar_stage`'s rule, at the pool: a caller
        // whose frames the codec cannot take as they are gets host
        // buffers, and `is_surface` tells the truth about it rather than
        // letting MV-02 believe it is on the surface path.
        let pool =
            PlanarFramePool::new(1920, 1080, PlanarChroma::Yuv444, false, 1).expect("allocates");
        assert!(!pool.is_surface());
        assert!(pool.acquire().expect("one").surface_handles().is_none());
    }
}
