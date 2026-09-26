//! A decoded frame left on the GPU (LX-09).
//!
//! What a compressed receiver in [`crate::ConsumerFrames::Gpu`] mode hands
//! its consumer instead of a [`crate::VideoFrame`]: the codec's own planar
//! samples, in planes the decoder wrote on the GPU and the consumer reads
//! on the GPU, with the same timing and integrity facts a packed frame
//! carries. Nothing about it is a copy.
//!
//! **Holding it is holding the planes.** The frame came out of the
//! session's GPU pool, and dropping it is what gives the planes back to the
//! decoder — so a consumer that submits GPU work reading them keeps the
//! frame alive until that work has completed, not merely until it has been
//! submitted. Dropped early, the decoder may write the next picture into
//! planes the display is still reading.

use lunalux_timebase::MediaTime;
use st2110_core::format::VideoFormat;

use crate::frame::FrameIntegrity;
use crate::planar_frame::PlanarFrame;

/// One decoded frame, as GPU-resident planes.
#[derive(Debug)]
pub struct GpuVideoFrame {
    /// The three planes, in the codec's chroma structure
    /// ([`PlanarFrame::geometry`]), full-range 16-bit samples (ruling 3).
    pub planes: PlanarFrame,
    /// The stream's format: its colorimetry is what a display converts
    /// with. The pixel format names the wire's, which these planes are not.
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    /// RTP timestamp (90 kHz) shared by every packet of this frame.
    pub rtp_time: u32,
    /// When the frame started arriving, on the session's timebase.
    pub arrival: MediaTime,
    /// Whether every coded unit of it arrived.
    pub integrity: FrameIntegrity,
    /// Frames the session has assembled before this one, as
    /// [`crate::VideoFrame::index`] counts them.
    pub index: u64,
}

impl GpuVideoFrame {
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
}
