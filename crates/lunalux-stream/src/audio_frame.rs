//! What an audio receiver hands its consumer.
//!
//! The audio half of `../lunalux-meta/interfaces/frame-model.md`, whose
//! "Open until STABLE" list has had *"audio frame type (M5, with 2110-30):
//! sample-buffer struct + A/V pairing rule"* on it since M2/M3 close. This
//! is the sample-buffer struct; the pairing rule is M5-01b's, and the two
//! fields it will need — [`AudioFrame::rtp_time`] and
//! [`AudioFrame::arrival`] — are here and mean exactly what their video
//! counterparts mean.
//!
//! # One packet, one frame
//!
//! A [`VideoFrame`](crate::VideoFrame) is the product of reassembling
//! thousands of packets. An [`AudioFrame`] is one RTP packet's payload, and
//! that is not a simplification — it is what 2110-30 *is*. There is no
//! marker bit, no payload header, and nothing that spans packets: a
//! millisecond of audio arrives whole or does not arrive. So the session
//! delivers each packet as it lands, from a pool of buffers one packet
//! long, and a consumer that wants larger blocks concatenates them itself
//! (they are contiguous by construction: consecutive `rtp_time`s differ by
//! exactly `sample_frames`).
//!
//! Which is also why there is no `AudioIntegrity`. A video frame can be
//! *partly* here, so `FrameIntegrity` has to exist to say so honestly. An
//! audio packet cannot: what is missing is a whole packet, and the place
//! that is reported is the session's counters — never by handing over a
//! millisecond of silence and calling it audio.
//!
//! # Wire-native, like everything else
//!
//! The bytes are exactly what arrived: interleaved, big-endian L16 or L24
//! (ADR 0004's principle — we transport what the wire carries and convert
//! at the edge). [`AudioFrame::unpack_into`] is the reference conversion to
//! `i32` samples for a consumer that wants numbers, and it is the caller's
//! buffer that it writes into, so nothing here allocates either.

use std::fmt;

use lunalux_timebase::MediaTime;
use st2110_core::audio::{self, AudioError, AudioFormat};

use crate::frame::FrameBuf;

/// One ST 2110-30 packet's audio, as it existed on the wire, plus identity
/// and timing.
///
/// Immutable once delivered: consumers read or copy it, then drop it (which
/// recycles the buffer).
#[derive(Debug)]
pub struct AudioFrame {
    /// Sample layout, rate and channel count.
    pub format: AudioFormat,
    /// Wire-native interleaved samples, `sample_frames × channels ×
    /// bytes_per_sample` long. **Not** converted.
    pub data: FrameBuf,
    /// Sample frames (one sample per channel) carried here.
    pub sample_frames: u32,
    /// RTP timestamp of this packet's *first* sample, on the essence's own
    /// clock (48 kHz for 2110-30). Advances by `sample_frames` per packet,
    /// which is what makes two consecutive frames provably contiguous.
    pub rtp_time: u32,
    /// When it arrived, on the session's timebase — the receive stamp of
    /// this packet, exactly as `VideoFrame::arrival` is the stamp of a
    /// frame's *first* packet. Best-effort, and no better than the stamp
    /// `lunalux-net` could take.
    pub arrival: MediaTime,
    /// Packets this session has delivered before this one — a counter a
    /// consumer can watch for gaps without reading session stats. Counts
    /// packets *delivered*, so a jump here is a packet the consumer will
    /// never see, whatever the reason.
    pub index: u64,
}

impl AudioFrame {
    /// Interleaved samples carried here: `sample_frames × channels`.
    pub fn samples(&self) -> usize {
        self.sample_frames as usize * self.format.channels as usize
    }

    /// How long this packet's audio lasts, in nanoseconds. Reporting only —
    /// the wire's timestamps are the authority, exactly as with a declared
    /// video frame rate.
    pub fn duration_ns(&self) -> u64 {
        self.format.duration_ns(self.sample_frames)
    }

    /// The RTP timestamp of the sample *after* this packet's last one —
    /// which is the next packet's `rtp_time` when nothing is missing, and
    /// the cheapest continuity check a consumer can make.
    pub fn rtp_time_end(&self) -> u32 {
        self.rtp_time.wrapping_add(self.sample_frames)
    }

    /// Unpack into caller-supplied `i32` samples, returning how many were
    /// written. The reference conversion: interleaved, in the format's own
    /// range, sign-extended.
    pub fn unpack_into(&self, out: &mut [i32]) -> Result<usize, AudioError> {
        audio::unpack(&self.format, &self.data, out)
    }

    /// One channel's samples, unpacked into `out` (which must hold
    /// `sample_frames`). `None` if `channel` is not in this format.
    ///
    /// De-interleaving here rather than in every consumer, because getting
    /// it wrong is silent: a stereo pair read with the stride of a
    /// four-channel essence is still plausible-sounding audio.
    pub fn channel_into(&self, channel: u16, out: &mut [i32]) -> Option<usize> {
        if channel >= self.format.channels {
            return None;
        }
        let frames = self.sample_frames as usize;
        if out.len() < frames {
            return None;
        }
        let width = self.format.bytes_per_sample();
        let stride = self.format.sample_frame_bytes();
        let bits = self.format.sample.bits();
        let shift = 32 - bits;
        for (frame, slot) in out[..frames].iter_mut().enumerate() {
            let at = frame * stride + channel as usize * width;
            let bytes = self.data.get(at..at + width)?;
            let mut raw = 0u32;
            for b in bytes {
                raw = (raw << 8) | u32::from(*b);
            }
            *slot = ((raw << shift) as i32) >> shift;
        }
        Some(frames)
    }
}

impl fmt::Display for AudioFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} sample frames of {} at rtp {}",
            self.sample_frames, self.format, self.rtp_time
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::FramePool;
    use st2110_core::audio::SampleFormat;

    fn frame(format: AudioFormat, samples: &[i32]) -> AudioFrame {
        let bytes = samples.len() * format.bytes_per_sample();
        let pool = FramePool::new(bytes, 1).expect("a pool of one packet");
        let mut buf = pool.acquire().expect("a buffer");
        let written = audio::pack(&format, samples, &mut buf).expect("in range");
        buf.set_len(written);
        AudioFrame {
            format,
            data: buf,
            sample_frames: (samples.len() / format.channels as usize) as u32,
            rtp_time: 1000,
            arrival: MediaTime(42),
            index: 7,
        }
    }

    #[test]
    fn a_frame_describes_its_own_geometry_in_time_and_samples() {
        let format = AudioFormat::l24_48k_stereo();
        let frame = frame(format, &[1, -1, 2, -2, 3, -3]);
        assert_eq!(frame.sample_frames, 3);
        assert_eq!(frame.samples(), 6);
        assert_eq!(frame.data.len(), 18);
        assert_eq!(frame.duration_ns(), 62_500, "3 samples at 48 kHz");
        assert_eq!(frame.rtp_time_end(), 1003);
        assert_eq!(
            frame.to_string(),
            "3 sample frames of L24 48000 Hz 2ch at rtp 1000"
        );
    }

    #[test]
    fn unpacking_returns_exactly_what_was_packed() {
        let format = AudioFormat::l24_48k_stereo();
        let samples = [0, -1, 8_388_607, -8_388_608, 5, -5];
        let frame = frame(format, &samples);
        let mut out = [0i32; 6];
        assert_eq!(frame.unpack_into(&mut out).unwrap(), 6);
        assert_eq!(out, samples);
    }

    /// A stereo pair read with a four-channel stride is still
    /// plausible-sounding audio, which is why de-interleaving lives here
    /// and not in every consumer.
    #[test]
    fn channels_de_interleave_by_the_formats_own_stride() {
        let format = AudioFormat::new(SampleFormat::L16, 48_000, 3).unwrap();
        let frame = frame(format, &[10, 20, 30, 11, 21, 31]);
        let mut out = [0i32; 2];
        assert_eq!(frame.channel_into(0, &mut out), Some(2));
        assert_eq!(out, [10, 11]);
        assert_eq!(frame.channel_into(2, &mut out), Some(2));
        assert_eq!(out, [30, 31]);
        assert_eq!(frame.channel_into(3, &mut out), None, "no such channel");
        assert_eq!(
            frame.channel_into(0, &mut [0i32; 1]),
            None,
            "and a buffer too small is refused, not truncated"
        );
    }

    #[test]
    fn negative_samples_survive_de_interleaving() {
        let format = AudioFormat::l24_48k_stereo();
        let frame = frame(format, &[-1, 1, -8_388_608, 8_388_607]);
        let mut out = [0i32; 2];
        frame.channel_into(0, &mut out).unwrap();
        assert_eq!(out, [-1, -8_388_608]);
        frame.channel_into(1, &mut out).unwrap();
        assert_eq!(out, [1, 8_388_607]);
    }
}
