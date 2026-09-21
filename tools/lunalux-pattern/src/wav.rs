//! `--audio-wav`: send a file the operator made as the audio essence.
//!
//! The owner's channel-identification workflow is a set of TTS-spoken
//! per-channel WAVs ("channel one", "channel two", …) made outside this
//! tool. That is a permanent path, not a stopgap for the generated
//! [`crate::ident`] signal: a person's own recording says things a beep
//! count cannot, and the tool's job is to put it on the wire unaltered.
//!
//! # Unaltered is the whole contract
//!
//! Nothing here resamples, re-depths, fans a mono file out across
//! channels, or folds a wide one down. Every one of those is a decision
//! about someone else's audio, and a test signal that quietly made one
//! would be believed. So the file's own sample rate, bit depth and channel
//! count *are* the essence's, and anything this engine cannot send as-is
//! is refused by name with the fix in the sentence — `tone.rs`'s habit,
//! for the same reason.
//!
//! That is also what makes the round trip bit-exact: a 24-bit sample in
//! the file is the same 24-bit sample in the RTP payload, because no
//! arithmetic ever touches it.
//!
//! # Read once, at start
//!
//! The whole file is decoded into memory before the session opens.
//! [`AudioSource::fill`] then copies interleaved frames out of a `Vec` and
//! does no allocation and no I/O, which is what the send path requires —
//! a disk read between two packets is a late packet.
//!
//! # A file is a function of position too
//!
//! The file loops, and the loop is `at % frames` rather than a cursor, so
//! this source has the same property [`crate::tone::Tone`] does: the
//! samples at a position do not depend on how the generator got there, and
//! the audio stays on the same media clock and epoch as the picture
//! however long the run lasts. A seam at the loop point is the file's own
//! (its last sample meeting its first); this adds none.

use std::path::Path;

use lunalux_stream::AudioSource;
use st2110_core::audio::{SampleFormat, MAX_CHANNELS};

/// `WAVE_FORMAT_PCM`: the only encoding on the wire here.
const FORMAT_PCM: u16 = 1;
/// `WAVE_FORMAT_EXTENSIBLE`, the wrapper anything above two channels is
/// normally written as. Accepted only when its sub-format is PCM — the
/// samples are then byte-for-byte what a plain PCM file would hold.
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// The most decoded audio this tool will hold in memory, in bytes.
///
/// The essence is read into RAM at start precisely so the send path never
/// touches the disk, which means the file's size is the process's
/// footprint. A quarter of a gigabyte is minutes of 16-channel audio —
/// far more than an identification recording — and refusing above it is
/// more useful than being killed by the allocator mid-run.
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

/// A PCM WAV file, decoded, as an [`AudioSource`].
#[derive(Debug, Clone)]
pub struct Wav {
    sample: SampleFormat,
    sample_rate: u32,
    channels: u16,
    /// Sample frames in the file — the loop length.
    frames: u64,
    /// Channel-interleaved samples, in the wire format's range.
    samples: Vec<i32>,
    /// What to call this file in the banner.
    name: String,
}

impl Wav {
    /// Read and decode `path`, or say why it cannot be sent as-is.
    pub fn read(path: &Path) -> Result<Self, String> {
        let bytes =
            std::fs::read(path).map_err(|e| format!("--audio-wav {}: {e}", path.display()))?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Self::parse(&bytes, &name)
    }

    /// The decode itself, separated from the filesystem so it can be
    /// tested against bytes built in memory.
    fn parse(bytes: &[u8], name: &str) -> Result<Self, String> {
        let refuse = |why: String| Err(format!("--audio-wav {name}: {why}"));
        if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
            if bytes.len() >= 4 && &bytes[0..4] == b"RF64" {
                return refuse(
                    "this is an RF64 file, not a RIFF WAV. Re-export it as a WAV under 4 GB."
                        .to_string(),
                );
            }
            return refuse("this is not a RIFF WAVE file".to_string());
        }

        // Walk the chunks. `fmt ` and `data` can appear in either order and
        // with anything in between (LIST, bext, fact), so both are looked
        // for rather than assumed to be first.
        let mut fmt: Option<Fmt> = None;
        let mut data: Option<&[u8]> = None;
        let mut at = 12usize;
        while at + 8 <= bytes.len() {
            let id = &bytes[at..at + 4];
            let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            let body_at = at + 8;
            // A chunk that claims more than the file holds is a truncated
            // file: say so rather than silently sending the part that
            // arrived.
            let end = body_at
                .checked_add(size)
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| {
                    format!(
                        "--audio-wav {name}: the '{}' chunk claims {size} bytes but the file ends \
                         after {}. It is truncated.",
                        String::from_utf8_lossy(id),
                        bytes.len() - body_at
                    )
                })?;
            match id {
                b"fmt " => fmt = Some(Fmt::parse(&bytes[body_at..end], name)?),
                b"data" => data = Some(&bytes[body_at..end]),
                _ => {}
            }
            // Chunks are padded to an even length; the pad byte is not
            // counted in `size`.
            at = end + (size & 1);
        }

        let fmt = fmt.ok_or_else(|| {
            format!("--audio-wav {name}: there is no 'fmt ' chunk, so nothing says what the samples are")
        })?;
        let data = data.ok_or_else(|| {
            format!("--audio-wav {name}: there is no 'data' chunk, so there are no samples in it")
        })?;

        let sample = match fmt.bits {
            16 => SampleFormat::L16,
            24 => SampleFormat::L24,
            other => {
                return refuse(format!(
                    "the samples are {other}-bit. This engine sends L16 and L24 and does not \
                     convert depth — re-export it as 16- or 24-bit PCM."
                ))
            }
        };
        if fmt.sample_rate != REQUIRED_SAMPLE_RATE {
            return refuse(format!(
                "it is a {} Hz file. ST 2110-30 audio is {REQUIRED_SAMPLE_RATE} Hz and this tool \
                 does not resample — re-export it at {REQUIRED_SAMPLE_RATE} Hz.",
                fmt.sample_rate
            ));
        }
        if fmt.channels == 0 || fmt.channels > MAX_CHANNELS {
            return refuse(format!(
                "it declares {} channels; an essence may carry 1..={MAX_CHANNELS}.",
                fmt.channels
            ));
        }

        let channels = usize::from(fmt.channels);
        let frame_bytes = channels * usize::from(fmt.bits / 8);
        if fmt.block_align != 0 && usize::from(fmt.block_align) != frame_bytes {
            return refuse(format!(
                "its 'fmt ' chunk is inconsistent: {} channels of {}-bit samples is {frame_bytes} \
                 bytes a sample frame, but the block alignment says {}.",
                fmt.channels, fmt.bits, fmt.block_align
            ));
        }
        if !data.len().is_multiple_of(frame_bytes) {
            return refuse(format!(
                "its 'data' chunk is {} bytes, which is not a whole number of {frame_bytes}-byte \
                 sample frames. It is truncated.",
                data.len()
            ));
        }
        let frames = (data.len() / frame_bytes) as u64;
        if frames == 0 {
            return refuse("its 'data' chunk is empty: there is no audio in it.".to_string());
        }
        let decoded = frames * channels as u64 * 4;
        if decoded > MAX_DECODED_BYTES {
            return refuse(format!(
                "it decodes to {} MiB of samples, over the {} MiB this tool will hold. The essence \
                 is read into memory at start so the send path never touches the disk — send a \
                 shorter file.",
                decoded / (1024 * 1024),
                MAX_DECODED_BYTES / (1024 * 1024)
            ));
        }

        // The one loop that touches every sample. Sign-extending, never
        // scaling: the value that was in the file is the value that goes
        // on the wire.
        let mut samples = Vec::with_capacity((frames as usize) * channels);
        match fmt.bits {
            16 => samples.extend(
                data.chunks_exact(2)
                    .map(|b| i32::from(i16::from_le_bytes([b[0], b[1]]))),
            ),
            _ => samples.extend(data.chunks_exact(3).map(|b| {
                // 24-bit little-endian two's complement, sign-extended
                // into the top byte.
                i32::from_le_bytes([b[0], b[1], b[2], if b[2] & 0x80 != 0 { 0xFF } else { 0 }])
            })),
        }

        Ok(Self {
            sample,
            sample_rate: fmt.sample_rate,
            channels: fmt.channels,
            frames,
            samples,
            name: name.to_string(),
        })
    }

    /// Channels in the file. The caller checks this against anything the
    /// command line asked for — see `main.rs`, which refuses rather than
    /// guessing a fan-out.
    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// The file's sample rate. Always [`REQUIRED_SAMPLE_RATE`] — a file
    /// at any other rate was refused — but read from the file rather than
    /// assumed, so the essence is described by what was actually decoded.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// The file's bit depth as `--depth`'s spelling, so the essence can be
    /// built from it.
    pub fn depth_bits(&self) -> u32 {
        match self.sample {
            SampleFormat::L16 => 16,
            _ => 24,
        }
    }

    /// One phrase naming what is being sent, for the banner and the log.
    pub fn describe(&self) -> String {
        format!(
            "{} ({} ch, {}-bit, {:.2} s, looping)",
            self.name,
            self.channels,
            self.depth_bits(),
            self.frames as f64 / f64::from(self.sample_rate),
        )
    }
}

/// ST 2110-30's sample rate, and the only one this tool will send.
const REQUIRED_SAMPLE_RATE: u32 = 48_000;

/// The fields of a `fmt ` chunk this decoder cares about.
#[derive(Debug, Clone, Copy)]
struct Fmt {
    channels: u16,
    sample_rate: u32,
    block_align: u16,
    bits: u16,
}

impl Fmt {
    fn parse(body: &[u8], name: &str) -> Result<Self, String> {
        if body.len() < 16 {
            return Err(format!(
                "--audio-wav {name}: its 'fmt ' chunk is {} bytes; a PCM one is at least 16.",
                body.len()
            ));
        }
        let tag = u16::from_le_bytes(body[0..2].try_into().unwrap());
        match tag {
            FORMAT_PCM => {}
            FORMAT_EXTENSIBLE => {
                // The real encoding is the first two bytes of the
                // sub-format GUID, 24 bytes into the extension.
                let sub = body
                    .get(24..26)
                    .map(|b| u16::from_le_bytes(b.try_into().unwrap()));
                if sub != Some(FORMAT_PCM) {
                    return Err(format!(
                        "--audio-wav {name}: it is WAVE_FORMAT_EXTENSIBLE carrying sub-format {}, \
                         not PCM. This tool sends PCM only — re-export it as 16- or 24-bit PCM.",
                        sub.map(|s| format!("{s:#06x}"))
                            .unwrap_or_else(|| "(missing)".to_string())
                    ));
                }
            }
            3 => {
                return Err(format!(
                    "--audio-wav {name}: it is IEEE float audio, not PCM. This tool does not \
                     convert format — re-export it as 16- or 24-bit PCM."
                ))
            }
            other => {
                return Err(format!(
                    "--audio-wav {name}: its encoding is WAVE format {other:#06x}, not PCM. This \
                     tool sends PCM only — re-export it as 16- or 24-bit PCM."
                ))
            }
        }
        Ok(Self {
            channels: u16::from_le_bytes(body[2..4].try_into().unwrap()),
            sample_rate: u32::from_le_bytes(body[4..8].try_into().unwrap()),
            block_align: u16::from_le_bytes(body[12..14].try_into().unwrap()),
            bits: u16::from_le_bytes(body[14..16].try_into().unwrap()),
        })
    }
}

impl AudioSource for Wav {
    fn fill(&mut self, at: u64, samples: &mut [i32]) {
        let channels = self.channels as usize;
        for (frame, chunk) in samples.chunks_mut(channels).enumerate() {
            // `% frames` rather than a cursor: the samples at a position
            // do not depend on how we got there, so the loop is seamless
            // across a restart and stays on the session's epoch.
            let source = ((at + frame as u64) % self.frames) as usize * channels;
            let wanted = chunk.len().min(channels);
            chunk[..wanted].copy_from_slice(&self.samples[source..source + wanted]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a WAV in memory, so the decoder is tested against bytes this
    /// file's own reader never wrote.
    fn wav(
        tag: u16,
        channels: u16,
        rate: u32,
        bits: u16,
        frames: &[i32],
        extension: &[u8],
    ) -> Vec<u8> {
        let bytes_per = usize::from(bits / 8);
        let block_align = usize::from(channels) * bytes_per;
        let mut data = Vec::new();
        for sample in frames {
            data.extend_from_slice(&sample.to_le_bytes()[..bytes_per]);
        }
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&tag.to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&(rate * block_align as u32).to_le_bytes());
        fmt.extend_from_slice(&(block_align as u16).to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        fmt.extend_from_slice(extension);

        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((4 + 8 + fmt.len() + 8 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    /// A PCM sub-format GUID extension for WAVE_FORMAT_EXTENSIBLE.
    fn pcm_extension(bits: u16) -> Vec<u8> {
        let mut ext = Vec::new();
        ext.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        ext.extend_from_slice(&bits.to_le_bytes()); // valid bits
        ext.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        ext.extend_from_slice(&FORMAT_PCM.to_le_bytes());
        ext.extend_from_slice(&[0u8; 14]); // the rest of the GUID
        ext
    }

    /// The contract, in one test: what was in the file is what comes out
    /// of the source, sample for sample.
    #[test]
    fn a_pcm_file_round_trips_bit_exact_into_the_sample_stream() {
        for (bits, values) in [
            (16u16, vec![0, 1, -1, 32_767, -32_768, 4, -4, 100]),
            (24u16, vec![0, 1, -1, 8_388_607, -8_388_608, 4, -4, 100]),
        ] {
            let bytes = wav(FORMAT_PCM, 2, 48_000, bits, &values, &[]);
            let mut file = Wav::parse(&bytes, "ids.wav").expect("a legal PCM wav");
            assert_eq!(file.depth_bits(), u32::from(bits));
            assert_eq!(file.channels(), 2);
            let mut out = vec![0i32; values.len()];
            file.fill(0, &mut out);
            assert_eq!(out, values, "{bits}-bit samples did not survive the decode");
        }
    }

    /// The loop is `at % frames`, so the source is a pure function of
    /// position and the seam is wherever the file's own end is.
    #[test]
    fn the_file_loops_seamlessly_and_is_a_pure_function_of_position() {
        let values: Vec<i32> = (0..24).map(|n| n * 1000 - 12_000).collect();
        let bytes = wav(FORMAT_PCM, 3, 48_000, 24, &values, &[]);
        let mut walked = Wav::parse(&bytes, "ids.wav").expect("a legal wav");
        let mut jumped = walked.clone();
        let (mut a, mut b) = (vec![0i32; 12], vec![0i32; 12]);
        // 4 sample frames a call, landing past several wraps of the
        // 8-frame file.
        for at in (0..=4_000u64).step_by(4) {
            walked.fill(at, &mut a);
        }
        jumped.fill(4_000, &mut b);
        assert_eq!(a, b);

        // And the wrap itself: frame 8 is frame 0 again.
        let mut once = walked.clone();
        let (mut first, mut wrapped) = (vec![0i32; 12], vec![0i32; 12]);
        once.fill(0, &mut first);
        once.fill(8, &mut wrapped);
        assert_eq!(first, wrapped, "an 8-frame file did not loop at 8 frames");
    }

    /// Above two channels a real file is normally EXTENSIBLE; its samples
    /// are still plain PCM, so it is accepted and nothing is converted.
    #[test]
    fn an_extensible_pcm_file_is_accepted_unchanged() {
        let values: Vec<i32> = (0..32).map(|n| n - 16).collect();
        let bytes = wav(
            FORMAT_EXTENSIBLE,
            16,
            48_000,
            24,
            &values,
            &pcm_extension(24),
        );
        let mut file = Wav::parse(&bytes, "ids16.wav").expect("extensible PCM is PCM");
        assert_eq!(file.channels(), 16);
        let mut out = vec![0i32; 32];
        file.fill(0, &mut out);
        assert_eq!(out, values);
    }

    /// Chunks this decoder does not care about are stepped over, including
    /// an odd-length one, whose pad byte is not counted in its size.
    #[test]
    fn chunks_it_does_not_understand_are_skipped() {
        let plain = wav(FORMAT_PCM, 1, 48_000, 16, &[7, -7], &[]);
        // Splice a 3-byte LIST chunk in before `fmt `. Its length is odd,
        // so it carries a pad byte that its declared size does not count —
        // the case a decoder that trusts `size` alone walks off.
        let mut bytes = plain[..12].to_vec();
        bytes.extend_from_slice(b"LIST");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(b"abc\0");
        bytes.extend_from_slice(&plain[12..]);
        let mut file = Wav::parse(&bytes, "ids.wav").expect("a wav with a LIST chunk");
        let mut out = vec![0i32; 2];
        file.fill(0, &mut out);
        assert_eq!(out, vec![7, -7]);
    }

    /// Every refusal names itself: what is wrong, and what to change.
    #[test]
    fn what_cannot_be_sent_as_is_is_refused_by_name() {
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (b"not a wav at all".to_vec(), "not a RIFF WAVE"),
            (
                wav(FORMAT_PCM, 2, 44_100, 16, &[0, 0], &[]),
                "does not resample",
            ),
            (wav(FORMAT_PCM, 2, 48_000, 8, &[0, 0], &[]), "8-bit"),
            (wav(FORMAT_PCM, 2, 48_000, 32, &[0, 0], &[]), "32-bit"),
            (wav(3, 2, 48_000, 16, &[0, 0], &[]), "IEEE float"),
            (wav(0x0011, 2, 48_000, 16, &[0, 0], &[]), "PCM only"),
            (wav(FORMAT_PCM, 2, 48_000, 16, &[], &[]), "no audio in it"),
            (
                wav(
                    FORMAT_EXTENSIBLE,
                    2,
                    48_000,
                    16,
                    &[0, 0],
                    &pcm_extension(16)[..8],
                ),
                "not PCM",
            ),
        ];
        for (bytes, expected) in cases {
            let err = Wav::parse(&bytes, "ids.wav").expect_err("this file cannot be sent as-is");
            assert!(
                err.contains(expected) && err.contains("--audio-wav ids.wav"),
                "refusal did not name {expected:?}: {err}"
            );
        }
    }

    /// A `data` chunk that stops mid-frame is a truncated file, not a
    /// stream with a short last frame.
    #[test]
    fn a_data_chunk_that_is_not_whole_frames_is_refused() {
        // Two sample frames of 3-byte samples: 12 bytes of `data`.
        let mut bytes = wav(FORMAT_PCM, 2, 48_000, 24, &[1, 2, 3, 4], &[]);
        // Drop two bytes off `data`, and off its declared size, leaving a
        // partial sample frame.
        let size_at = bytes.len() - 12 - 4;
        bytes[size_at..size_at + 4].copy_from_slice(&10u32.to_le_bytes());
        bytes.truncate(bytes.len() - 2);
        let err = Wav::parse(&bytes, "ids.wav").expect_err("a partial frame is not sendable");
        assert!(err.contains("truncated"), "{err}");
    }

    /// A chunk claiming more bytes than the file holds is a truncated
    /// file: said, not silently sent short.
    #[test]
    fn a_chunk_longer_than_the_file_is_refused() {
        let mut bytes = wav(FORMAT_PCM, 2, 48_000, 16, &[1, 2, 3, 4], &[]);
        let size_at = bytes.len() - 8 - 4;
        bytes[size_at..size_at + 4].copy_from_slice(&9_000u32.to_le_bytes());
        let err = Wav::parse(&bytes, "ids.wav").expect_err("a truncated file is not sendable");
        assert!(err.contains("truncated"), "{err}");
    }

    /// The shape the file declares is the shape the essence takes — these
    /// three accessors are what `main.rs` builds the sender's audio
    /// format out of, so the far end is told exactly what was decoded.
    #[test]
    fn the_essence_is_the_files_own_shape() {
        let bytes = wav(FORMAT_PCM, 6, 48_000, 24, &[0i32; 6 * 4], &[]);
        let file = Wav::parse(&bytes, "ids6.wav").expect("a legal wav");
        assert_eq!(file.channels(), 6);
        assert_eq!(file.sample_rate(), 48_000);
        assert_eq!(file.depth_bits(), 24);
        assert!(file.describe().contains("6 ch"), "{}", file.describe());
    }
}
