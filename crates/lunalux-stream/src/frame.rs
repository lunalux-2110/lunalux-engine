//! What a receiver hands its consumer: `../lunalux-meta/interfaces/frame-model.md`.
//!
//! A [`VideoFrame`] is one frame as it existed on the wire — wire-native
//! bytes, not converted (ADR 0004: GPU conversion is the consumer's job) —
//! plus identity, timing, and an honest account of whether it is whole.
//!
//! Frame buffers come from a [`FramePool`], which is the packet
//! [`BufferPool`] ratified in M2-01 sized to whole frames instead of
//! datagrams: the same fixed slab, the same lock-free free list, the same
//! "dropping the frame returns its buffer" ownership story. Reusing it was a
//! requirement of the M2-02 brief, and it means there is exactly one pool
//! implementation in the engine to reason about.

use std::fmt;
use std::ops::{Deref, DerefMut};

use lunalux_net::{BufferPool, PoolBuf};
#[cfg(target_os = "macos")]
use lunalux_surface::{MappedSurface, Surface, SurfaceDesc};
use lunalux_timebase::MediaTime;
use st2110_core::format::VideoFormat;

use crate::error::StreamError;

/// An owned frame buffer, in one of two storages (ADR 0025).
///
/// Derefs to the frame's bytes either way: `height` rows of
/// [`VideoFormat::row_bytes`], row-major. What differs is where those bytes
/// live.
///
/// - **Host bytes** — a buffer from a [`FramePool`], which is everything
///   this engine did before 2026-09-14 and everything a CPU producer still
///   does. Dropping it returns the buffer to its pool, so a consumer holds
///   a frame only as long as it needs it.
/// - **A platform surface** — an `IOSurface` on Darwin, mapped for CPU
///   access. A producer whose pixels are already on the GPU submits the
///   surface it owns instead of paying the 1.5 ms/frame staging copy that
///   pushing 12.4 MB through host memory costs (C-01 measured it), and a
///   codec plugin that declared `ACCEPTS_SURFACE` is handed the surface
///   itself rather than a copy of its bytes.
///
/// **The seam does not move.** `acquire()`/`submit()` are unchanged, a
/// producer that never heard of a surface is unaffected in code and in
/// behaviour, and nothing in this type makes a producer aware of storage it
/// did not choose. That is the whole of ADR 0025's claim, and the fact that
/// no producer file changed when this type did is its acceptance test.
///
/// # Why `Deref` cannot fail
///
/// A surface has to be locked before the CPU may read it, and locking is a
/// system call that can in principle fail — but a [`FrameBuf`] takes that
/// lock once, when it is constructed, and holds it until it drops. So by
/// the time anything can deref one, the mapping is already established and
/// the bytes are already there. [`FrameBuf::from_surface`] is where the
/// fallibility lives, and it is the only place it lives.
pub struct FrameBuf {
    storage: FrameStorage,
}

/// Where a [`FrameBuf`]'s bytes are.
///
/// The enum, not a trait object: there are exactly two answers today, a
/// third (some other platform's surface) is the reason ADR 0025 chose an
/// enum at all, and dispatching a `Deref` through a vtable on the frame
/// path would be a cost paid per access for a shape nothing needs.
enum FrameStorage {
    /// A pooled host-memory buffer.
    Host(PoolBuf),
    /// A platform surface, mapped for CPU access for this frame's lifetime.
    #[cfg(target_os = "macos")]
    Surface(MappedSurface),
}

impl FrameBuf {
    /// Wrap host bytes that came from a pool.
    ///
    /// `pub` because [`FramePool::acquire`] is not the only source of a
    /// pooled buffer in this engine — the send path takes frame buffers
    /// from a pool the *engine* owns — but this is plumbing, not a producer
    /// API.
    pub fn from_host(buf: PoolBuf) -> Self {
        Self {
            storage: FrameStorage::Host(buf),
        }
    }

    /// Take a surface and map it, producing a frame backed by it.
    ///
    /// The one fallible step in a surface frame's life: after this returns
    /// `Ok`, the mapping is established and every later access is
    /// infallible. Mapping failure is a real system refusal, reported
    /// rather than swallowed — a caller that gets one has a surface it
    /// cannot use, and turning that into an empty frame would be exactly
    /// the kind of silent lie this engine counts instead of telling.
    #[cfg(target_os = "macos")]
    pub fn from_surface(surface: Surface) -> Result<Self, StreamError> {
        let bytes = surface.len();
        let mapped = MappedSurface::new(surface)
            .map_err(|source| StreamError::MapSurface { bytes, source })?;
        Ok(Self {
            storage: FrameStorage::Surface(mapped),
        })
    }

    /// Allocate a surface of `bytes` and map it, producing a frame backed
    /// by it.
    ///
    /// The shape a test wants, and the shape a GPU producer that has not
    /// got a surface from somewhere else yet wants.
    #[cfg(target_os = "macos")]
    pub fn new_surface(bytes: usize) -> Result<Self, StreamError> {
        let surface = Surface::new(SurfaceDesc::linear(bytes))
            .map_err(|source| StreamError::MapSurface { bytes, source })?;
        Self::from_surface(surface)
    }

    /// Which storage this frame is in.
    pub fn storage_kind(&self) -> FrameStorageKind {
        match &self.storage {
            FrameStorage::Host(_) => FrameStorageKind::Host,
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(_) => FrameStorageKind::Surface,
        }
    }

    /// The platform surface behind this frame, or `None` for host bytes.
    ///
    /// What a codec plugin that declared `ACCEPTS_SURFACE` is given, and
    /// the reason a GPU producer pays nothing: the surface goes to the
    /// encoder as itself, never as a copy of its bytes.
    #[cfg(target_os = "macos")]
    pub fn surface(&self) -> Option<&Surface> {
        match &self.storage {
            FrameStorage::Host(_) => None,
            FrameStorage::Surface(mapped) => Some(mapped.surface()),
        }
    }

    /// Where a host frame's bytes start and how many whole pages hold them
    /// (MV-19): what a window on a unified-memory Mac maps as a GPU buffer
    /// and unpacks from where reassembly wrote it, instead of copying the
    /// frame into a buffer of its own. `None` for a surface frame, and for
    /// a pool too small to be page-aligned (see `lunalux_net::PoolBuf`).
    ///
    /// The pointer is valid while this `FrameBuf` is alive; a reader that
    /// hands it to the GPU keeps the frame until the GPU is done with it.
    pub fn page_span(&self) -> Option<(std::ptr::NonNull<u8>, usize)> {
        match &self.storage {
            FrameStorage::Host(buf) => buf.page_span(),
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(_) => None,
        }
    }

    /// Bytes this buffer could hold, whatever its current length.
    pub fn capacity(&self) -> usize {
        match &self.storage {
            FrameStorage::Host(buf) => buf.capacity(),
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(mapped) => mapped.len(),
        }
    }

    /// The whole buffer as writable bytes, for a producer filling a frame.
    pub fn fill_mut(&mut self) -> &mut [u8] {
        match &mut self.storage {
            FrameStorage::Host(buf) => buf.fill_mut(),
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(mapped) => &mut mapped[..],
        }
    }

    /// Declare how many of the buffer's bytes are valid.
    ///
    /// A no-op on surface storage, whose length is the allocation the
    /// system made and is not ours to shorten: the surface is the unit of
    /// sharing, and a consumer that reads its length is asking the kernel,
    /// not us.
    pub fn set_len(&mut self, len: usize) {
        match &mut self.storage {
            FrameStorage::Host(buf) => buf.set_len(len),
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(_) => {}
        }
    }

    /// Shorten the valid bytes to `len`, keeping the buffer.
    ///
    /// A no-op on surface storage, for the reason [`set_len`](Self::set_len)
    /// gives.
    pub fn truncate(&mut self, len: usize) {
        match &mut self.storage {
            FrameStorage::Host(buf) => buf.truncate(len),
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(_) => {}
        }
    }
}

/// Which of [`FrameBuf`]'s storages a frame is in.
///
/// Exposed so a consumer, a probe or a log line can say which path a frame
/// took without guessing — "0 staging copies" is a claim worth being able
/// to check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameStorageKind {
    /// Pooled host memory.
    Host,
    /// A platform surface (`IOSurface` on Darwin).
    Surface,
}

impl fmt::Display for FrameStorageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FrameStorageKind::Host => "host",
            FrameStorageKind::Surface => "surface",
        })
    }
}

impl Deref for FrameBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.storage {
            FrameStorage::Host(buf) => buf,
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(mapped) => mapped,
        }
    }
}

impl DerefMut for FrameBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        match &mut self.storage {
            FrameStorage::Host(buf) => buf,
            #[cfg(target_os = "macos")]
            FrameStorage::Surface(mapped) => mapped,
        }
    }
}

impl fmt::Debug for FrameBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameBuf")
            .field("storage", &self.storage_kind())
            .field("len", &self.len())
            .finish()
    }
}

/// Reassembly honesty: was every packet of this frame accounted for?
///
/// v1 policy (frame-model.md): damaged frames are *delivered* flagged —
/// showing something beats a black frame on a lossy show floor — and
/// filtering them is the consumer's business.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameIntegrity {
    /// Every packet arrived and the sender marked the frame finished.
    Complete,
    /// Packets are missing, or the frame's marker packet never arrived.
    /// The frame's pixel data still contains everything that *did* arrive.
    Damaged {
        /// Packets provably missing from this frame. Zero means the frame's
        /// marker packet is what went missing: the pixels may in fact all
        /// be here, but nothing proves it.
        missing_packets: u32,
    },
}

impl fmt::Display for FrameIntegrity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameIntegrity::Complete => f.write_str("complete"),
            FrameIntegrity::Damaged { missing_packets } => {
                write!(f, "damaged (missing {missing_packets} packets)")
            }
        }
    }
}

/// One video frame as it existed on the wire, plus identity and timing.
///
/// Immutable once delivered: consumers read, copy or upload it, then drop it
/// (which recycles the buffer). The bytes are **not** converted — 4:2:2
/// 10-bit pgroups, row-major, exactly as the sender packed them.
#[derive(Debug)]
pub struct VideoFrame {
    /// Sampling, depth, colorimetry, scan mode.
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    /// Wire-native bytes, `height * row_bytes` long.
    pub data: FrameBuf,
    /// RTP timestamp (90 kHz) shared by every packet of this frame.
    pub rtp_time: u32,
    /// When the frame *started* arriving: the receive stamp of its first
    /// packet, on the session's timebase. Best-effort, and no better than
    /// the stamp `lunalux-net` could take (see packet-model.md on
    /// `rx_time`).
    pub arrival: MediaTime,
    /// Whether reassembly found everything.
    pub integrity: FrameIntegrity,
    /// Frames the session has assembled before this one — a frame counter a
    /// consumer can watch for gaps of its own accord, without reading
    /// session stats. Counts frames the session *assembled*, including any
    /// it had to drop, so a jump here is real loss.
    pub index: u64,
}

impl VideoFrame {
    /// Whether this frame is whole.
    pub fn is_complete(&self) -> bool {
        self.integrity == FrameIntegrity::Complete
    }

    /// Packets provably missing, zero for a complete frame.
    pub fn missing_packets(&self) -> u32 {
        match self.integrity {
            FrameIntegrity::Complete => 0,
            FrameIntegrity::Damaged { missing_packets } => missing_packets,
        }
    }

    /// Bytes per packed scan row.
    pub fn row_bytes(&self) -> usize {
        // The session validated this geometry before the session existed;
        // a frame with impossible geometry cannot be constructed.
        self.data.len() / self.height.max(1) as usize
    }

    /// One row of wire-native bytes, or `None` if `y` is out of range.
    pub fn row(&self, y: u32) -> Option<&[u8]> {
        if y >= self.height {
            return None;
        }
        let row_bytes = self.row_bytes();
        let start = y as usize * row_bytes;
        self.data.get(start..start + row_bytes)
    }
}

/// A fixed-capacity pool of frame-sized buffers, allocated once.
///
/// Sized in *frames*, because that is the unit a receiver runs out of: one
/// frame being filled, plus whatever the delivery queue holds, plus whatever
/// the consumer is still looking at. Exhaustion is a counted drop, never an
/// allocation (packet-model.md rule 1).
#[derive(Debug, Clone)]
pub struct FramePool {
    pool: BufferPool,
    frame_bytes: usize,
}

impl FramePool {
    /// Allocate `frames` buffers of `frame_bytes` each, up front.
    pub fn new(frame_bytes: usize, frames: usize) -> Result<Self, StreamError> {
        if frame_bytes == 0 {
            return Err(StreamError::InvalidFramePool {
                reason: "frame_bytes must be at least 1",
            });
        }
        if frames == 0 {
            return Err(StreamError::InvalidFramePool {
                reason: "a session needs at least one frame buffer",
            });
        }
        Ok(Self {
            pool: BufferPool::new(frames, frame_bytes)?,
            frame_bytes,
        })
    }

    /// Allocate `frames` buffers sized for one frame of this format and
    /// geometry.
    pub fn for_geometry(
        format: &VideoFormat,
        width: u32,
        height: u32,
        frames: usize,
    ) -> Result<Self, StreamError> {
        Self::new(format.frame_bytes(width, height)?, frames)
    }

    /// Take a buffer whose full length is already valid (frame buffers are
    /// written by scan-line placement, which fills them in any order), or
    /// `None` when every buffer is still in use.
    ///
    /// Never allocates, never blocks. The bytes are whatever the buffer's
    /// previous frame left behind: a frame with holes shows the older frame
    /// through them, which is the wire-native equivalent of tearing and is
    /// exactly what a hardware receiver with one frame store does.
    pub fn acquire(&self) -> Option<FrameBuf> {
        let mut buf = self.pool.acquire()?;
        buf.set_len(self.frame_bytes);
        Some(FrameBuf::from_host(buf))
    }

    /// Bytes per frame buffer.
    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// Total frame buffers in the pool.
    pub fn frames(&self) -> usize {
        self.pool.capacity()
    }

    /// Buffers currently checked out (being filled, queued, or held by the
    /// consumer). A snapshot.
    pub fn in_use(&self) -> usize {
        self.pool.in_use()
    }

    /// Buffers currently free. A snapshot.
    pub fn available(&self) -> usize {
        self.pool.available()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::format::Colorimetry;

    fn format() -> VideoFormat {
        VideoFormat::ycbcr422_10(Colorimetry::Bt709)
    }

    #[test]
    fn pool_is_sized_in_frames_and_hands_out_full_length_buffers() {
        let pool = FramePool::for_geometry(&format(), 64, 4, 2).unwrap();
        assert_eq!(pool.frame_bytes(), 64 / 2 * 5 * 4);
        assert_eq!(pool.frames(), 2);

        let a = pool.acquire().unwrap();
        assert_eq!(a.len(), pool.frame_bytes(), "the whole frame is valid");
        let b = pool.acquire().unwrap();
        assert!(pool.acquire().is_none(), "exhaustion is None, not a malloc");
        assert_eq!(pool.in_use(), 2);

        drop(a);
        drop(b);
        assert_eq!(pool.available(), 2, "dropping a frame recycles its buffer");
    }

    #[test]
    fn a_frame_from_the_pool_says_where_its_pages_are() {
        let pool = FramePool::for_geometry(&format(), 1920, 1080, 1).unwrap();
        let buf = pool.acquire().unwrap();
        let (start, span) = buf.page_span().expect("a frame pool is page-aligned");
        assert_eq!(start.as_ptr().cast_const(), buf.as_ptr());
        assert!(span >= buf.len());
        let tiny = FramePool::for_geometry(&format(), 4, 3, 1).unwrap();
        assert!(tiny.acquire().unwrap().page_span().is_none());
    }

    #[test]
    fn degenerate_pools_and_geometry_are_errors_not_panics() {
        assert!(FramePool::new(0, 4).is_err());
        assert!(FramePool::new(100, 0).is_err());
        assert!(FramePool::for_geometry(&format(), 1921, 1080, 1).is_err());
    }

    #[test]
    fn frame_rows_are_addressable_and_bounded() {
        let pool = FramePool::for_geometry(&format(), 4, 3, 1).unwrap();
        let mut buf = pool.acquire().unwrap();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = i as u8;
        }
        let frame = VideoFrame {
            format: format(),
            width: 4,
            height: 3,
            data: buf,
            rtp_time: 1234,
            arrival: MediaTime(9),
            integrity: FrameIntegrity::Complete,
            index: 7,
        };
        assert_eq!(frame.row_bytes(), 10);
        assert_eq!(frame.row(0).unwrap(), &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(frame.row(2).unwrap()[0], 20);
        assert!(frame.row(3).is_none());
        assert!(frame.is_complete());
        assert_eq!(frame.missing_packets(), 0);
    }

    #[test]
    fn a_pooled_frame_is_host_storage_and_says_so() {
        let pool = FramePool::for_geometry(&format(), 64, 4, 1).unwrap();
        let buf = pool.acquire().unwrap();
        assert_eq!(buf.storage_kind(), FrameStorageKind::Host);
        assert_eq!(buf.storage_kind().to_string(), "host");
        #[cfg(target_os = "macos")]
        assert!(buf.surface().is_none(), "host bytes are not a surface");
    }

    /// ADR 0025's claim, as a test: the two storages are interchangeable
    /// everywhere a producer touches a frame. Same calls, same bytes, same
    /// answers — the only difference is where the memory came from.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_surface_frame_answers_every_question_a_pooled_one_does() {
        let pool = FramePool::for_geometry(&format(), 64, 4, 1).unwrap();
        let bytes = pool.frame_bytes();

        let mut host = pool.acquire().unwrap();
        let mut surface = FrameBuf::new_surface(bytes).expect("a surface frame");

        assert_eq!(surface.storage_kind(), FrameStorageKind::Surface);
        assert_eq!(surface.storage_kind().to_string(), "surface");
        assert_eq!(surface.len(), host.len());
        assert_eq!(surface.capacity(), host.capacity());
        assert!(
            surface.surface().is_some(),
            "the handle a plugin that accepts surfaces is given"
        );

        // The producer-side calls, run against both storages unchanged.
        host.fill_mut().fill(0xA5);
        surface.fill_mut().fill(0xA5);
        assert_eq!(&host[..], &surface[..]);
        host[3] = 7;
        surface[3] = 7;
        assert_eq!(&host[..], &surface[..], "DerefMut reaches both the same");
    }

    /// A surface's length is the allocation the system made, and shortening
    /// it is not ours to do — stated here so the no-op is a decision on the
    /// record rather than something a caller discovers.
    #[cfg(target_os = "macos")]
    #[test]
    fn set_len_shortens_host_bytes_and_leaves_a_surface_whole() {
        let pool = FramePool::for_geometry(&format(), 64, 4, 1).unwrap();
        let mut host = pool.acquire().unwrap();
        let mut surface = FrameBuf::new_surface(pool.frame_bytes()).expect("a surface frame");
        let full = surface.len();

        host.set_len(10);
        surface.set_len(10);
        assert_eq!(host.len(), 10);
        assert_eq!(surface.len(), full, "a surface is the unit of sharing");

        host.truncate(4);
        surface.truncate(4);
        assert_eq!(host.len(), 4);
        assert_eq!(surface.len(), full);
    }

    /// A GPU producer submits the surface it already owns: no staging copy,
    /// and the surface that comes out the other side is the same object,
    /// which is the whole of what "pays nothing" means.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_frame_made_from_someone_elses_surface_hands_back_that_same_surface() {
        use lunalux_surface::{Surface, SurfaceDesc};

        let produced = Surface::new(SurfaceDesc::linear(1024)).expect("a surface");
        let ptr = produced.as_ptr();
        let mut frame = FrameBuf::from_surface(produced.clone()).expect("a surface frame");
        frame.fill_mut()[100] = 0x5A;

        assert_eq!(
            frame.surface().expect("a surface").as_ptr(),
            ptr,
            "the same surface, not a copy of it"
        );
        // And the producer, still holding its own reference, sees the write.
        assert_eq!(produced.map().expect("mappable")[100], 0x5A);
    }

    /// Whatever storage a frame is in, a `VideoFrame` built on it addresses
    /// rows identically — the consumer side of "the seam does not move".
    #[cfg(target_os = "macos")]
    #[test]
    fn rows_read_the_same_out_of_either_storage() {
        let mut surface = FrameBuf::new_surface(4 * 3 * 10).expect("a surface frame");
        for (i, b) in surface.fill_mut().iter_mut().enumerate() {
            *b = i as u8;
        }
        let frame = VideoFrame {
            format: format(),
            width: 4,
            height: 3,
            data: surface,
            rtp_time: 1234,
            arrival: MediaTime(9),
            integrity: FrameIntegrity::Complete,
            index: 7,
        };
        assert_eq!(frame.row_bytes(), 40);
        assert_eq!(frame.row(0).unwrap()[0..4], [0, 1, 2, 3]);
        assert_eq!(frame.row(2).unwrap()[0], 80);
        assert!(frame.row(3).is_none());
    }

    #[test]
    fn damaged_frames_report_what_is_missing() {
        let integrity = FrameIntegrity::Damaged {
            missing_packets: 12,
        };
        assert_eq!(integrity.to_string(), "damaged (missing 12 packets)");
        assert_eq!(FrameIntegrity::Complete.to_string(), "complete");
    }
}
