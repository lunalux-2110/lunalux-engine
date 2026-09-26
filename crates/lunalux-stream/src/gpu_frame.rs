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

use crate::frame::{FrameIntegrity, VideoFrame};
use crate::planar_frame::PlanarFrame;

/// What every delivered video frame says about itself, whatever its pixels
/// are in (LX-09).
///
/// A display's statistics and an A/V skew measurement read these and
/// nothing else, so one implementation of each serves a packed
/// [`VideoFrame`] and a [`GpuVideoFrame`] alike — which is what keeps the
/// GPU consumer's numbers the same numbers as the packed one's.
pub trait DeliveredFrame {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    /// RTP timestamp (90 kHz) of the frame.
    fn rtp_time(&self) -> u32;
    /// When the frame started arriving, on the session's timebase.
    fn arrival(&self) -> MediaTime;
    fn integrity(&self) -> FrameIntegrity;
    /// Frames the session assembled before this one.
    fn index(&self) -> u64;
}

macro_rules! delivered_frame {
    ($t:ty) => {
        impl DeliveredFrame for $t {
            fn width(&self) -> u32 {
                self.width
            }
            fn height(&self) -> u32 {
                self.height
            }
            fn rtp_time(&self) -> u32 {
                self.rtp_time
            }
            fn arrival(&self) -> MediaTime {
                self.arrival
            }
            fn integrity(&self) -> FrameIntegrity {
                self.integrity
            }
            fn index(&self) -> u64 {
                self.index
            }
        }
    };
}
delivered_frame!(VideoFrame);
delivered_frame!(GpuVideoFrame);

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
