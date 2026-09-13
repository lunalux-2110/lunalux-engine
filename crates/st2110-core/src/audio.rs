//! ST 2110-30 (AES67) linear PCM: samples ↔ payload bytes, and the loss
//! detection an audio receiver drives.
//!
//! The audio half of this crate's charter, and the same shape as the video
//! half: bytes and samples in, bytes and samples out, no sockets, no
//! clocks, no allocation. [`crate::pgroup`] is to video what [`pack`] and
//! [`unpack`] are to audio; [`crate::reassemble`] is to video what
//! [`PacketTracker`] is to audio.
//!
//! # What a 2110-30 payload is
//!
//! Nothing but samples. Unlike 2110-20 there is no payload header at all:
//! an RTP packet's payload is `sample_frames × channels` samples,
//! **interleaved by channel**, each one big-endian two's complement, 2
//! bytes for [`SampleFormat::L16`] and 3 for [`SampleFormat::L24`]. All the
//! structure lives in the description (`a=rtpmap:<pt> L24/48000/2`,
//! `a=ptime:1`) and in the RTP header, whose timestamp counts *sample
//! frames* on the 48 kHz clock ([`crate::AUDIO_RTP_CLOCK_HZ`]) and advances
//! by exactly the packet's sample-frame count.
//!
//! Which means a 2110-30 receiver has a harder job than it looks: there is
//! no marker bit, no row number, and no way to tell from a packet's *bytes*
//! that anything is missing. Sequence numbers are the only evidence, which
//! is why [`PacketTracker`] exists and why it is as careful as it is.
//!
//! # Samples are integers in the format's own range
//!
//! [`pack`] takes `i32` sample values in the range the wire format can
//! actually hold — ±2^15 for L16, ±2^23 for L24 — and [`unpack`] returns
//! them sign-extended into the same range. Deliberately *not* normalised to
//! a float or left-justified into 32 bits: this crate transports what the
//! wire carries (ADR 0004's principle, applied to audio), and a value that
//! does not fit is a caller error with a name
//! ([`AudioError::SampleOutOfRange`]) rather than a silent clip.

use thiserror::Error;

/// The default ST 2110-30 packet time: 1 ms, which is 48 sample frames at
/// 48 kHz.
///
/// 2110-30's conformance levels are built around it, every device this
/// project has met emits it, and it is what makes the audio grid line up
/// with a video frame grid at every standard rate. 125 µs exists for
/// level-C senders; nothing here forbids it, it simply is not the default.
pub const DEFAULT_PTIME_NS: u64 = 1_000_000;

/// The most channels one audio essence may declare.
///
/// Not a standards number — ST 2110-30 tops out at 8 channels for its own
/// conformance levels and AES67 says nothing this restrictive. It is a
/// bound on what a *declaration* may make this engine size a buffer for,
/// the same precedent `MAXUDP` set on the video side: a number that
/// arrives from the network sizes an allocation only within a ceiling we
/// chose.
pub const MAX_CHANNELS: u16 = 64;

/// Packets accepted as "late" (behind the highest sequence number seen)
/// rather than treated as a different sequence. 1024 packets is a whole
/// second of 1 ms audio — far more reordering than a 2110 network should
/// ever produce.
pub const DEFAULT_REORDER_WINDOW: u16 = 1024;

/// A forward sequence jump larger than this is not loss, it is a different
/// sequence: sender restart, SSRC reuse, or a capture stitched together.
/// Charging thousands of missing packets would be a lie, so
/// [`PacketTracker`] resynchronises instead.
pub const MAX_FORWARD_GAP: u16 = 8192;

/// How many packets of a detected gap are tracked individually, so a
/// reordered packet filling one of them is recovered exactly once. Wider
/// gaps still count as loss in full; only the fill-once bookkeeping stops
/// after the first 64 slots.
pub const GAP_FILL_TRACKING: u32 = 64;

/// What can go wrong turning samples into a payload or back.
///
/// All of it caller error or malformed network data — neither is a reason
/// to panic, per conventions.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum AudioError {
    #[error("channel count {channels} is not usable: must be 1..={MAX_CHANNELS}")]
    InvalidChannels { channels: u16 },
    #[error("sample rate {sample_rate} Hz is not a rate: must be non-zero")]
    InvalidSampleRate { sample_rate: u32 },
    #[error(
        "packet time {ptime_ns} ns is not a whole number of samples at {sample_rate} Hz \
         (it would be {exact_num}/{exact_den} of one)"
    )]
    UnsupportedPtime {
        ptime_ns: u64,
        sample_rate: u32,
        exact_num: u64,
        exact_den: u64,
    },
    #[error("packet time {ptime_ns} ns carries no samples at {sample_rate} Hz")]
    EmptyPtime { ptime_ns: u64, sample_rate: u32 },
    #[error(
        "payload of {len} bytes is not a whole number of {sample_frame_bytes}-byte sample frames \
         ({channels} channels x {bytes_per_sample} bytes)"
    )]
    PayloadNotWholeFrames {
        len: usize,
        sample_frame_bytes: usize,
        channels: u16,
        bytes_per_sample: usize,
    },
    #[error("{samples} samples is not a whole number of {channels}-channel sample frames")]
    SamplesNotWholeFrames { samples: usize, channels: u16 },
    #[error("buffer too small: need {needed} bytes or slots, have {available}")]
    BufferTooSmall { needed: usize, available: usize },
    #[error("sample {index} is {value}, outside {format}'s range {min}..={max}")]
    SampleOutOfRange {
        index: usize,
        value: i32,
        format: SampleFormat,
        min: i32,
        max: i32,
    },
}

/// The wire layout of one sample: AES67 linear PCM, big-endian two's
/// complement.
///
/// The audio counterpart of [`crate::format::PixelFormat`], and an enum for
/// the same reason: adding a sample format is a compile-visible event, so
/// nothing silently mis-decodes a depth nobody wrote the packing for. L20
/// exists in AES67 and is not here because no device this project has met
/// emits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    /// 16-bit, 2 bytes per sample. `a=rtpmap:<pt> L16/48000/<ch>`.
    L16,
    /// 24-bit, 3 bytes per sample — the ST 2110-30 default.
    /// `a=rtpmap:<pt> L24/48000/<ch>`.
    L24,
}

impl SampleFormat {
    /// Bytes one sample of this format occupies on the wire.
    pub fn bytes_per_sample(self) -> usize {
        match self {
            SampleFormat::L16 => 2,
            SampleFormat::L24 => 3,
        }
    }

    /// Bits of resolution.
    pub fn bits(self) -> u32 {
        match self {
            SampleFormat::L16 => 16,
            SampleFormat::L24 => 24,
        }
    }

    /// The RTP encoding name SDP spells this with.
    pub fn encoding_name(self) -> &'static str {
        match self {
            SampleFormat::L16 => "L16",
            SampleFormat::L24 => "L24",
        }
    }

    /// Digital full scale: the magnitude a sample of amplitude 1.0 would
    /// have. Note the positive maximum is one less than this — two's
    /// complement is not symmetric, and pretending otherwise is how a
    /// full-amplitude tone acquires a click.
    pub fn full_scale(self) -> i32 {
        1i32 << (self.bits() - 1)
    }

    /// Smallest and largest sample value this format can carry.
    pub fn range(self) -> (i32, i32) {
        (-self.full_scale(), self.full_scale() - 1)
    }
}

impl std::fmt::Display for SampleFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.encoding_name())
    }
}

/// What the bytes of a 2110-30 payload are: sample layout, rate, and how
/// many channels are interleaved into each sample frame.
///
/// The audio counterpart of [`crate::format::VideoFormat`] — the *engine's*
/// format, owned here because this crate owns the wire math, with
/// `lunalux_sdp::AudioFmtp` as the *declared* one and `lunalux-stream`
/// mapping between them at session-configuration time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    pub sample: SampleFormat,
    /// Sampling frequency in Hz, which is also this essence's RTP clock
    /// rate. ST 2110-30 is 48 kHz; 44.1 and 96 are legal AES67 and simply
    /// change the arithmetic.
    pub sample_rate: u32,
    /// Channels interleaved into one sample frame.
    pub channels: u16,
}

impl AudioFormat {
    /// A format, with everything impossible about it refused here rather
    /// than discovered in a buffer size later.
    pub fn new(sample: SampleFormat, sample_rate: u32, channels: u16) -> Result<Self, AudioError> {
        if sample_rate == 0 {
            return Err(AudioError::InvalidSampleRate { sample_rate });
        }
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(AudioError::InvalidChannels { channels });
        }
        Ok(Self {
            sample,
            sample_rate,
            channels,
        })
    }

    /// The ST 2110-30 default an operator means when they say "audio":
    /// 24-bit, 48 kHz, stereo.
    pub fn l24_48k_stereo() -> Self {
        Self {
            sample: SampleFormat::L24,
            sample_rate: crate::AUDIO_RTP_CLOCK_HZ,
            channels: 2,
        }
    }

    /// Bytes one sample occupies.
    pub fn bytes_per_sample(&self) -> usize {
        self.sample.bytes_per_sample()
    }

    /// Bytes in one *sample frame*: one sample for every channel, which is
    /// the unit an RTP timestamp counts and the unit a payload is always a
    /// whole number of.
    pub fn sample_frame_bytes(&self) -> usize {
        self.channels as usize * self.bytes_per_sample()
    }

    /// Sample frames in one packet of `ptime_ns`.
    ///
    /// Exact or refused: a packet time that does not land on a whole sample
    /// would make the RTP timestamp step fractional, and a media clock that
    /// rounds every millisecond is a media clock that drifts. Named in the
    /// error, with the fraction it actually came to, so an operator can see
    /// what to change.
    pub fn samples_per_ptime(&self, ptime_ns: u64) -> Result<u32, AudioError> {
        let num = ptime_ns as u128 * self.sample_rate as u128;
        let den = 1_000_000_000u128;
        if !num.is_multiple_of(den) {
            let gcd = gcd(num, den);
            return Err(AudioError::UnsupportedPtime {
                ptime_ns,
                sample_rate: self.sample_rate,
                exact_num: (num / gcd).min(u64::MAX as u128) as u64,
                exact_den: (den / gcd).min(u64::MAX as u128) as u64,
            });
        }
        let frames = num / den;
        if frames == 0 {
            return Err(AudioError::EmptyPtime {
                ptime_ns,
                sample_rate: self.sample_rate,
            });
        }
        Ok(frames.min(u32::MAX as u128) as u32)
    }

    /// Payload bytes `sample_frames` of this format occupy.
    pub fn payload_bytes(&self, sample_frames: u32) -> usize {
        sample_frames as usize * self.sample_frame_bytes()
    }

    /// Sample frames a payload of `len` bytes carries, or an error naming
    /// why those bytes cannot be this format's.
    ///
    /// This is the whole of a 2110-30 receiver's structural validation: a
    /// payload either divides into sample frames or it does not, and a
    /// stream whose packets do not is a stream we are reading with the
    /// wrong description.
    pub fn sample_frames_in(&self, len: usize) -> Result<u32, AudioError> {
        let frame = self.sample_frame_bytes();
        if len == 0 || !len.is_multiple_of(frame) {
            return Err(AudioError::PayloadNotWholeFrames {
                len,
                sample_frame_bytes: frame,
                channels: self.channels,
                bytes_per_sample: self.bytes_per_sample(),
            });
        }
        Ok((len / frame) as u32)
    }

    /// How long `sample_frames` of this format last, in nanoseconds —
    /// reporting only, exactly as a declared frame rate is on the video
    /// side. The wire's timestamps are the authority.
    pub fn duration_ns(&self, sample_frames: u32) -> u64 {
        (sample_frames as u128 * 1_000_000_000 / self.sample_rate.max(1) as u128) as u64
    }
}

impl std::fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} Hz {}ch",
            self.sample, self.sample_rate, self.channels
        )
    }
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Pack interleaved sample values into a 2110-30 payload, returning the
/// bytes written.
///
/// `samples` is channel-interleaved and must be a whole number of sample
/// frames. Values outside the format's [`SampleFormat::range`] are refused
/// by index rather than clipped: a clip is a decision about someone's
/// audio, and this crate does not make those.
pub fn pack(format: &AudioFormat, samples: &[i32], out: &mut [u8]) -> Result<usize, AudioError> {
    let channels = format.channels as usize;
    if !samples.len().is_multiple_of(channels) {
        return Err(AudioError::SamplesNotWholeFrames {
            samples: samples.len(),
            channels: format.channels,
        });
    }
    let width = format.bytes_per_sample();
    let needed = samples.len() * width;
    if out.len() < needed {
        return Err(AudioError::BufferTooSmall {
            needed,
            available: out.len(),
        });
    }
    let (min, max) = format.sample.range();
    for (index, value) in samples.iter().copied().enumerate() {
        if value < min || value > max {
            return Err(AudioError::SampleOutOfRange {
                index,
                value,
                format: format.sample,
                min,
                max,
            });
        }
        let be = value.to_be_bytes();
        // Big-endian two's complement, most significant byte first: the
        // low `width` bytes of the 32-bit representation are exactly the
        // wire bytes once the value is known to be in range.
        out[index * width..index * width + width].copy_from_slice(&be[4 - width..]);
    }
    Ok(needed)
}

/// Unpack a 2110-30 payload into interleaved sample values, returning the
/// number of samples written (`sample_frames × channels`).
///
/// The inverse of [`pack`], sign-extending each sample into `i32`.
pub fn unpack(format: &AudioFormat, payload: &[u8], out: &mut [i32]) -> Result<usize, AudioError> {
    let frames = format.sample_frames_in(payload.len())?;
    let samples = frames as usize * format.channels as usize;
    if out.len() < samples {
        return Err(AudioError::BufferTooSmall {
            needed: samples,
            available: out.len(),
        });
    }
    let width = format.bytes_per_sample();
    let shift = 32 - format.sample.bits();
    for (index, slot) in out[..samples].iter_mut().enumerate() {
        let bytes = &payload[index * width..index * width + width];
        let mut raw = 0u32;
        for b in bytes {
            raw = (raw << 8) | u32::from(*b);
        }
        // Sign-extend by shifting the value up to the top of a 32-bit word
        // and back down arithmetically — no branch on the sign bit.
        *slot = ((raw << shift) as i32) >> shift;
    }
    Ok(samples)
}

// =====================================================================
// Loss detection
// =====================================================================

/// What one arriving audio packet turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketOutcome {
    /// The next packet in sequence, or the first one this tracker has
    /// seen.
    InOrder,
    /// Ahead of the expected sequence number: `missing` packets between
    /// the last one and this one never arrived.
    Lost { missing: u32 },
    /// Behind the highest sequence number seen, but inside the reorder
    /// window — so it is late, not lost, and it is still usable audio.
    ///
    /// `recovered` is true when it fills a slot in the most recently
    /// detected gap, which is the packet that was already counted as
    /// [`PacketOutcome::Lost`] turning up. A caller conserving its
    /// accounting subtracts these from its loss count; that is what
    /// [`crate`]'s consumers do, and it is why this is reported rather
    /// than folded in.
    Reordered { recovered: bool },
    /// A sequence number already accounted for.
    Duplicate,
    /// A jump too far to be loss ([`MAX_FORWARD_GAP`]) or too far back to
    /// be reordering: a sender restart, SSRC reuse, or two captures
    /// stitched together. The tracker restarts here rather than charging
    /// thousands of packets it never expected.
    Resync,
}

/// The audio counterpart of [`crate::reassemble::FrameAssembler`]: a pure
/// state machine, fed one RTP sequence number per packet, that says what
/// that packet was.
///
/// Pure and caller-driven — no buffers, no clock, no allocation. It exists
/// because sequence numbers are the *only* evidence a 2110-30 receiver has:
/// there is no marker bit to close anything and no payload header to be
/// short, so a packet that never arrives leaves nothing behind but a gap in
/// a 16-bit counter that wraps every 65 536 packets (about a minute at 1 ms
/// packets).
#[derive(Debug, Clone)]
pub struct PacketTracker {
    /// Highest sequence number seen, extended to 32 bits across wraps.
    highest: Option<u32>,
    reorder_window: u32,
    packets: u64,
    resyncs: u64,
    /// The most recent gap, so a packet arriving late into it is recovered
    /// exactly once. `filled` is a bitmap of the first
    /// [`GAP_FILL_TRACKING`] slots.
    gap: Option<Gap>,
}

#[derive(Debug, Clone, Copy)]
struct Gap {
    at: u32,
    len: u32,
    filled: u64,
}

impl PacketTracker {
    /// A tracker with [`DEFAULT_REORDER_WINDOW`].
    pub fn new() -> Self {
        Self::with_reorder_window(DEFAULT_REORDER_WINDOW)
    }

    /// A tracker accepting late packets up to `reorder_window` behind the
    /// highest seen. Clamped to [`MAX_FORWARD_GAP`], beyond which "late"
    /// and "a different sequence" are indistinguishable.
    pub fn with_reorder_window(reorder_window: u16) -> Self {
        Self {
            highest: None,
            reorder_window: reorder_window.min(MAX_FORWARD_GAP) as u32,
            packets: 0,
            resyncs: 0,
            gap: None,
        }
    }

    /// Packets pushed through this tracker, whatever became of them.
    pub fn packets(&self) -> u64 {
        self.packets
    }

    /// Sequence-space restarts detected.
    pub fn resyncs(&self) -> u64 {
        self.resyncs
    }

    /// The extended (32-bit, wrap-counting) sequence number of the highest
    /// packet seen, or `None` before the first one.
    pub fn highest_ext_seq(&self) -> Option<u32> {
        self.highest
    }

    /// Account for one packet by its RTP sequence number.
    pub fn push(&mut self, sequence_number: u16) -> PacketOutcome {
        self.packets += 1;
        let Some(highest) = self.highest else {
            self.highest = Some(u32::from(sequence_number));
            return PacketOutcome::InOrder;
        };

        // 16-bit sequence numbers wrap, so the *signed* distance from the
        // highest seen is the only meaningful reading of a new one: +1 is
        // the next packet whether or not 65535 just became 0.
        let delta = sequence_number.wrapping_sub(highest as u16);
        if delta == 0 {
            return PacketOutcome::Duplicate;
        }
        if delta <= MAX_FORWARD_GAP {
            let missing = u32::from(delta) - 1;
            self.highest = Some(highest.wrapping_add(u32::from(delta)));
            if missing == 0 {
                return PacketOutcome::InOrder;
            }
            self.gap = Some(Gap {
                at: highest.wrapping_add(1),
                len: missing,
                filled: 0,
            });
            return PacketOutcome::Lost { missing };
        }

        // Behind us. How far behind decides whether this is a late packet
        // or a different stream.
        let behind = u32::from(delta.wrapping_neg());
        if behind > self.reorder_window {
            self.resyncs += 1;
            self.highest = Some(u32::from(sequence_number));
            self.gap = None;
            return PacketOutcome::Resync;
        }
        let ext = highest.wrapping_sub(behind);
        PacketOutcome::Reordered {
            recovered: self.fill_gap(ext),
        }
    }

    /// Mark `ext` as arrived within the tracked gap, if it belongs to one
    /// and has not already been filled.
    fn fill_gap(&mut self, ext: u32) -> bool {
        let Some(gap) = &mut self.gap else {
            return false;
        };
        let offset = ext.wrapping_sub(gap.at);
        if offset >= gap.len {
            return false;
        }
        if offset >= GAP_FILL_TRACKING {
            // Outside the bitmap: counted as recovered once and not
            // tracked, which is the same bound `reassemble` accepts. A gap
            // this wide with reordering inside it is not a network this
            // project is trying to be exact about.
            return true;
        }
        let bit = 1u64 << offset;
        if gap.filled & bit != 0 {
            return false;
        }
        gap.filled |= bit;
        true
    }
}

impl Default for PacketTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l24_stereo() -> AudioFormat {
        AudioFormat::l24_48k_stereo()
    }

    #[test]
    fn the_default_format_is_the_one_every_2110_device_speaks() {
        let f = l24_stereo();
        assert_eq!(f.sample, SampleFormat::L24);
        assert_eq!(f.sample_rate, 48_000);
        assert_eq!(f.channels, 2);
        assert_eq!(f.sample_frame_bytes(), 6);
        // 1 ms at 48 kHz is 48 sample frames, 288 bytes of stereo L24 —
        // the number every 2110-30 packet capture shows.
        assert_eq!(f.samples_per_ptime(DEFAULT_PTIME_NS).unwrap(), 48);
        assert_eq!(f.payload_bytes(48), 288);
        assert_eq!(f.sample_frames_in(288).unwrap(), 48);
        assert_eq!(f.duration_ns(48), 1_000_000);
        assert_eq!(f.to_string(), "L24 48000 Hz 2ch");
    }

    #[test]
    fn l16_is_two_bytes_a_sample_and_says_so_everywhere() {
        let f = AudioFormat::new(SampleFormat::L16, 48_000, 2).unwrap();
        assert_eq!(f.bytes_per_sample(), 2);
        assert_eq!(f.sample_frame_bytes(), 4);
        assert_eq!(f.payload_bytes(48), 192);
        assert_eq!(f.sample.encoding_name(), "L16");
        assert_eq!(f.sample.range(), (-32_768, 32_767));
        assert_eq!(SampleFormat::L24.range(), (-8_388_608, 8_388_607));
    }

    #[test]
    fn impossible_formats_are_errors_not_panics() {
        assert_eq!(
            AudioFormat::new(SampleFormat::L24, 0, 2).unwrap_err(),
            AudioError::InvalidSampleRate { sample_rate: 0 }
        );
        assert_eq!(
            AudioFormat::new(SampleFormat::L24, 48_000, 0).unwrap_err(),
            AudioError::InvalidChannels { channels: 0 }
        );
        assert_eq!(
            AudioFormat::new(SampleFormat::L24, 48_000, MAX_CHANNELS + 1).unwrap_err(),
            AudioError::InvalidChannels {
                channels: MAX_CHANNELS + 1
            }
        );
    }

    /// A packet time that does not land on a whole sample would make the
    /// RTP timestamp step fractional. The error says what the fraction
    /// actually came to, because that is what tells an operator what to
    /// type instead.
    #[test]
    fn a_fractional_packet_time_is_refused_with_its_own_fraction() {
        let f = l24_stereo();
        let err = f.samples_per_ptime(333_333).unwrap_err();
        assert!(
            matches!(
                err,
                AudioError::UnsupportedPtime {
                    ptime_ns: 333_333,
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("48000"), "{err}");
        assert_eq!(
            f.samples_per_ptime(0).unwrap_err(),
            AudioError::EmptyPtime {
                ptime_ns: 0,
                sample_rate: 48_000
            }
        );
        // 125 µs is the other standard packet time, and it is exact.
        assert_eq!(f.samples_per_ptime(125_000).unwrap(), 6);
    }

    /// The only structural check a 2110-30 receiver can make on a payload,
    /// so it must name what it expected.
    #[test]
    fn a_payload_that_is_not_whole_sample_frames_is_refused_by_name() {
        let f = l24_stereo();
        let err = f.sample_frames_in(287).unwrap_err();
        assert_eq!(
            err,
            AudioError::PayloadNotWholeFrames {
                len: 287,
                sample_frame_bytes: 6,
                channels: 2,
                bytes_per_sample: 3,
            }
        );
        assert!(
            f.sample_frames_in(0).is_err(),
            "an empty payload is not audio"
        );
    }

    /// The packing itself, on values whose big-endian bytes can be read
    /// off the page. Negative numbers are the half that a hand-rolled
    /// packer gets wrong.
    #[test]
    fn l24_packs_big_endian_twos_complement() {
        let f = l24_stereo();
        let samples = [0i32, 1, -1, 8_388_607, -8_388_608, -2];
        let mut out = [0u8; 18];
        assert_eq!(pack(&f, &samples, &mut out).unwrap(), 18);
        assert_eq!(
            out,
            [
                0x00, 0x00, 0x00, // 0
                0x00, 0x00, 0x01, // 1
                0xFF, 0xFF, 0xFF, // -1
                0x7F, 0xFF, 0xFF, // +full scale
                0x80, 0x00, 0x00, // -full scale
                0xFF, 0xFF, 0xFE, // -2
            ]
        );

        let mut back = [0i32; 6];
        assert_eq!(unpack(&f, &out, &mut back).unwrap(), 6);
        assert_eq!(back, samples, "unpack sign-extends what pack wrote");
    }

    #[test]
    fn l16_packs_big_endian_twos_complement() {
        let f = AudioFormat::new(SampleFormat::L16, 48_000, 2).unwrap();
        let samples = [0i32, -1, 32_767, -32_768];
        let mut out = [0u8; 8];
        assert_eq!(pack(&f, &samples, &mut out).unwrap(), 8);
        assert_eq!(out, [0x00, 0x00, 0xFF, 0xFF, 0x7F, 0xFF, 0x80, 0x00]);

        let mut back = [0i32; 4];
        unpack(&f, &out, &mut back).unwrap();
        assert_eq!(back, samples);
    }

    /// Round-trip over every value a format can hold, which is the
    /// strongest statement available about a codec this small.
    #[test]
    fn every_l16_sample_value_round_trips() {
        let f = AudioFormat::new(SampleFormat::L16, 48_000, 1).unwrap();
        let samples: Vec<i32> = (-32_768..=32_767).collect();
        let mut bytes = vec![0u8; samples.len() * 2];
        pack(&f, &samples, &mut bytes).unwrap();
        let mut back = vec![0i32; samples.len()];
        unpack(&f, &bytes, &mut back).unwrap();
        assert_eq!(back, samples);
    }

    /// L24 has 16.7 million values; walk the boundaries and a stride
    /// through the middle rather than all of them.
    #[test]
    fn l24_round_trips_across_its_whole_range() {
        let f = AudioFormat::new(SampleFormat::L24, 48_000, 1).unwrap();
        let mut samples: Vec<i32> = (-8_388_608..8_388_607).step_by(997).collect();
        samples.extend([-8_388_608, -1, 0, 1, 8_388_607]);
        let mut bytes = vec![0u8; samples.len() * 3];
        pack(&f, &samples, &mut bytes).unwrap();
        let mut back = vec![0i32; samples.len()];
        unpack(&f, &bytes, &mut back).unwrap();
        assert_eq!(back, samples);
    }

    /// A clip is a decision about someone's audio. This crate declines to
    /// make it, and says which sample forced the question.
    #[test]
    fn a_sample_out_of_range_is_named_not_clipped() {
        let f = AudioFormat::new(SampleFormat::L16, 48_000, 1).unwrap();
        let err = pack(&f, &[0, 0, 40_000], &mut [0u8; 6]).unwrap_err();
        assert_eq!(
            err,
            AudioError::SampleOutOfRange {
                index: 2,
                value: 40_000,
                format: SampleFormat::L16,
                min: -32_768,
                max: 32_767,
            }
        );
        assert!(err.to_string().contains("L16"), "{err}");
    }

    #[test]
    fn short_buffers_and_partial_frames_are_errors() {
        let f = l24_stereo();
        assert_eq!(
            pack(&f, &[0, 0], &mut [0u8; 5]).unwrap_err(),
            AudioError::BufferTooSmall {
                needed: 6,
                available: 5
            }
        );
        assert_eq!(
            pack(&f, &[0, 0, 0], &mut [0u8; 9]).unwrap_err(),
            AudioError::SamplesNotWholeFrames {
                samples: 3,
                channels: 2
            }
        );
        assert_eq!(
            unpack(&f, &[0u8; 6], &mut [0i32; 1]).unwrap_err(),
            AudioError::BufferTooSmall {
                needed: 2,
                available: 1
            }
        );
    }

    // -----------------------------------------------------------------
    // PacketTracker
    // -----------------------------------------------------------------

    fn push_all(tracker: &mut PacketTracker, seqs: &[u16]) -> Vec<PacketOutcome> {
        seqs.iter().map(|s| tracker.push(*s)).collect()
    }

    #[test]
    fn a_clean_sequence_is_all_in_order() {
        let mut t = PacketTracker::new();
        let out = push_all(&mut t, &[100, 101, 102, 103]);
        assert!(out.iter().all(|o| *o == PacketOutcome::InOrder), "{out:?}");
        assert_eq!(t.packets(), 4);
        assert_eq!(t.resyncs(), 0);
    }

    #[test]
    fn a_gap_is_charged_once_with_its_size() {
        let mut t = PacketTracker::new();
        let out = push_all(&mut t, &[10, 11, 15, 16]);
        assert_eq!(
            out,
            vec![
                PacketOutcome::InOrder,
                PacketOutcome::InOrder,
                PacketOutcome::Lost { missing: 3 },
                PacketOutcome::InOrder,
            ]
        );
    }

    /// The packet that was counted lost turning up late has to be
    /// recoverable, or an audio receiver's loss figure permanently
    /// overstates a network that merely reorders.
    #[test]
    fn a_late_packet_filling_a_gap_is_recovered_exactly_once() {
        let mut t = PacketTracker::new();
        push_all(&mut t, &[10, 11, 14]);
        assert_eq!(
            t.push(12),
            PacketOutcome::Reordered { recovered: true },
            "12 was one of the two counted missing"
        );
        assert_eq!(
            t.push(12),
            PacketOutcome::Reordered { recovered: false },
            "and cannot be recovered twice"
        );
        assert_eq!(
            t.push(13),
            PacketOutcome::Reordered { recovered: true },
            "the other one is still outstanding"
        );
        // A late packet from before the gap is late, but it recovers
        // nothing — it was never counted missing.
        assert_eq!(t.push(9), PacketOutcome::Reordered { recovered: false });
    }

    #[test]
    fn a_repeated_sequence_number_is_a_duplicate() {
        let mut t = PacketTracker::new();
        push_all(&mut t, &[7, 8]);
        assert_eq!(t.push(8), PacketOutcome::Duplicate);
    }

    /// A minute of 1 ms packets is one wrap of the 16-bit counter, so this
    /// is not an edge case — it is Tuesday.
    #[test]
    fn sequence_numbers_wrap_without_inventing_loss() {
        let mut t = PacketTracker::new();
        let out = push_all(&mut t, &[65_533, 65_534, 65_535, 0, 1, 2]);
        assert!(out.iter().all(|o| *o == PacketOutcome::InOrder), "{out:?}");
        // And a gap across the wrap is still just a gap.
        let mut t = PacketTracker::new();
        push_all(&mut t, &[65_534]);
        assert_eq!(t.push(2), PacketOutcome::Lost { missing: 3 });
    }

    #[test]
    fn a_wild_jump_resyncs_instead_of_charging_thousands() {
        let mut t = PacketTracker::new();
        push_all(&mut t, &[100, 101]);
        assert_eq!(t.push(40_000), PacketOutcome::Resync);
        assert_eq!(t.resyncs(), 1);
        assert_eq!(t.push(40_001), PacketOutcome::InOrder);
    }

    #[test]
    fn a_packet_far_behind_resyncs_rather_than_pretending_to_be_late() {
        let mut t = PacketTracker::with_reorder_window(8);
        push_all(&mut t, &[1000, 1001]);
        assert_eq!(t.push(995), PacketOutcome::Reordered { recovered: false });
        assert_eq!(t.push(900), PacketOutcome::Resync);
        assert_eq!(t.highest_ext_seq(), Some(900));
    }

    #[test]
    fn the_reorder_window_is_clamped_to_the_forward_gap_limit() {
        let t = PacketTracker::with_reorder_window(u16::MAX);
        // Not asserted through a public field: push a packet exactly at
        // the limit and see that it is still called late.
        let mut t2 = t.clone();
        t2.push(0);
        assert_eq!(
            t2.push(0u16.wrapping_sub(MAX_FORWARD_GAP)),
            PacketOutcome::Reordered { recovered: false }
        );
    }
}
