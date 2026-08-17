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

use lunalux_net::{BufferPool, PoolBuf};
use lunalux_timebase::MediaTime;
use st2110_core::format::VideoFormat;

use crate::error::StreamError;

/// An owned, pooled frame buffer. Dropping it returns the buffer to its
/// [`FramePool`], so a consumer holds a frame only as long as it needs it.
///
/// Derefs to the frame's bytes: `height` rows of
/// [`VideoFormat::row_bytes`], row-major.
pub type FrameBuf = PoolBuf;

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
        Some(buf)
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
    fn damaged_frames_report_what_is_missing() {
        let integrity = FrameIntegrity::Damaged {
            missing_packets: 12,
        };
        assert_eq!(integrity.to_string(), "damaged (missing 12 packets)");
        assert_eq!(FrameIntegrity::Complete.to_string(), "complete");
    }
}
