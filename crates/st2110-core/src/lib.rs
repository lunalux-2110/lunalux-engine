//! Pure packet and pixel math for SMPTE ST 2110.
//!
//! No sockets, no clocks, no threads: bytes and pixels in, bytes and pixels
//! out, fully testable with golden vectors. Goal doc:
//! `../lunalux-meta/goals/st2110-core.md`. First real modules (RTP header
//! codec, YCbCr 4:2:2 10-bit pgroups) land with task brief M1-01.

pub mod audio;
pub mod coded;
pub mod convert;
pub mod font;
pub mod format;
pub mod pgroup;
pub mod planar;
pub mod reassemble;
pub mod rtp;
pub mod scanline;
pub mod srd;

/// RTP media clock rate for ST 2110-20 video streams (Hz).
pub const VIDEO_RTP_CLOCK_HZ: u32 = 90_000;

/// RTP media clock rate for ST 2110-30 (AES67) audio streams (Hz).
pub const AUDIO_RTP_CLOCK_HZ: u32 = 48_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_clock_is_90khz() {
        // ST 2110-10 mandates the 90 kHz RTP clock for video essences.
        assert_eq!(VIDEO_RTP_CLOCK_HZ, 90_000);
    }
}
