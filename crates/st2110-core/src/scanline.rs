//! Frame-level ST 2110-20 packetize/depacketize: turning a row-major buffer
//! of packed pgroups (see [`crate::pgroup`]) into a sequence of RFC 4175
//! payloads ([`crate::srd`]) that fit a caller-supplied size budget, and
//! placing parsed SRD segments back into a frame buffer.
//!
//! Scope, per the task brief: this module does packet *shape*, not stream
//! *policy*. [`Packetizer`] doesn't decide MTU or pacing — the payload
//! budget is an input. It doesn't set the RTP marker bit either — it reports
//! which payload is the frame's last one via [`PacketizedPayload::is_last`]
//! and leaves setting `M` on the wrapping RTP header to the caller.
//! [`Depacketizer`] only places already-parsed segments into a frame buffer
//! by declared geometry; it does no sequence tracking or loss handling
//! (that's `lunalux-stream`'s job).
//!
//! Frame data is row-major, one row per scan line, `width / 2 *
//! [pgroup::PGROUP_BYTES]` bytes per row (YCbCr 4:2:2 10-bit: 2 pixels per
//! pgroup). `width` must therefore be even. SRD `pixel_offset` is in pixels
//! per RFC 4175, so this module only ever fragments rows at pgroup (2-pixel)
//! boundaries — a fragment starting mid-pgroup cannot be expressed in this
//! pixel format and is rejected as [`ScanlineError::SegmentOffsetUnaligned`].

use crate::pgroup::PGROUP_BYTES;
use crate::srd::{self, SrdSegment, EXT_SEQ_NUM_LEN, MAX_15BIT, MAX_SRD_SEGMENTS, SRD_HEADER_LEN};
use thiserror::Error;

/// Errors from geometry validation, packetizing, and placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ScanlineError {
    #[error("width {width} must be even and non-zero")]
    InvalidWidth { width: u32 },
    #[error("height {height} must be non-zero and at most {max} (15-bit SRD row number)", max = MAX_15BIT as u32 + 1)]
    InvalidHeight { height: u32 },
    #[error(
        "frame buffer length {actual} does not match {expected} bytes expected for this geometry"
    )]
    FrameLengthMismatch { expected: usize, actual: usize },
    #[error("payload budget {budget} bytes too small to fit an SRD header + one pixel group ({min} bytes minimum)")]
    PayloadBudgetTooSmall { budget: usize, min: usize },
    #[error("building SRD payload: {0}")]
    Build(#[from] srd::SrdBuildError),
    #[error("segment {segment}: row {row} out of bounds for height {height}")]
    SegmentRowOutOfBounds {
        segment: usize,
        row: u16,
        height: u32,
    },
    #[error("segment {segment}: pixel_offset {pixel_offset} is not pgroup-aligned (must be even)")]
    SegmentOffsetUnaligned { segment: usize, pixel_offset: u16 },
    #[error(
        "segment {segment}: data length {len} is not a multiple of pgroup size ({PGROUP_BYTES})"
    )]
    SegmentLengthUnaligned { segment: usize, len: usize },
    #[error(
        "segment {segment}: row {row} fragment [offset {offset}, len {len}] overruns row length {row_bytes}"
    )]
    SegmentOverrunsRow {
        segment: usize,
        row: u16,
        offset: usize,
        len: usize,
        row_bytes: usize,
    },
    #[error("frame buffer too small: need {needed} bytes, have {available}")]
    FrameBufferTooSmall { needed: usize, available: usize },
}

/// Byte length of one packed scan row at `width` pixels (YCbCr 4:2:2
/// 10-bit: `width / 2` pgroups of [`PGROUP_BYTES`] each). `width` must be
/// even and non-zero.
pub fn row_bytes(width: u32) -> Result<usize, ScanlineError> {
    if width == 0 || !width.is_multiple_of(2) {
        return Err(ScanlineError::InvalidWidth { width });
    }
    Ok((width / 2) as usize * PGROUP_BYTES)
}

fn validate_geometry(width: u32, height: u32) -> Result<usize, ScanlineError> {
    let rb = row_bytes(width)?;
    if height == 0 || height > MAX_15BIT as u32 + 1 {
        return Err(ScanlineError::InvalidHeight { height });
    }
    Ok(rb)
}

/// Byte length of a whole row-major frame buffer at this geometry:
/// `height * row_bytes(width)`, with both dimensions validated.
///
/// This is the length [`Packetizer::new`] and [`Depacketizer::place`]
/// require of a frame buffer, and the size a pooled frame buffer is
/// allocated at.
pub fn frame_bytes(width: u32, height: u32) -> Result<usize, ScanlineError> {
    Ok(validate_geometry(width, height)? * height as usize)
}

/// One packetized payload's metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketizedPayload {
    /// Bytes written into the caller's buffer.
    pub len: usize,
    /// True iff this payload carries the last fragment of the frame.
    /// Callers conventionally set the RTP marker bit (`M`) on the packet
    /// wrapping this payload.
    pub is_last: bool,
}

/// Iterates a row-major packed-pgroup frame into a sequence of 2110-20
/// payloads, each within a caller-specified byte budget.
///
/// Rows split across payloads at pgroup (2-pixel) boundaries when they
/// don't fit the remaining budget; up to [`MAX_SRD_SEGMENTS`] SRDs are
/// packed per payload before starting a new one.
#[derive(Debug)]
pub struct Packetizer<'a> {
    height: u32,
    field: bool,
    frame: &'a [u8],
    row_bytes: usize,
    payload_budget: usize,
    row: u32,
    row_offset: usize,
}

impl<'a> Packetizer<'a> {
    /// `frame` is row-major packed pgroup bytes: `height` rows of
    /// `row_bytes(width)` bytes each. `field` sets the F bit on every SRD
    /// header this packetizer emits (progressive video: `false`).
    pub fn new(
        width: u32,
        height: u32,
        field: bool,
        frame: &'a [u8],
        payload_budget: usize,
    ) -> Result<Self, ScanlineError> {
        let row_bytes = validate_geometry(width, height)?;
        let expected = row_bytes * height as usize;
        if frame.len() != expected {
            return Err(ScanlineError::FrameLengthMismatch {
                expected,
                actual: frame.len(),
            });
        }
        let min_budget = EXT_SEQ_NUM_LEN + SRD_HEADER_LEN + PGROUP_BYTES;
        if payload_budget < min_budget {
            return Err(ScanlineError::PayloadBudgetTooSmall {
                budget: payload_budget,
                min: min_budget,
            });
        }
        Ok(Self {
            height,
            field,
            frame,
            row_bytes,
            payload_budget,
            row: 0,
            row_offset: 0,
        })
    }

    /// True once every row has been packetized.
    pub fn is_done(&self) -> bool {
        self.row >= self.height
    }

    /// Frame bytes consumed so far: the offset, within the row-major
    /// frame buffer, of the first byte the *next* payload will carry.
    ///
    /// This is a position in the image, which is what a sender's departure
    /// schedule is a function of. ST 2110-20 spreads a frame's packets
    /// across the active part of the frame period in raster order, so the
    /// packet carrying byte `b` of `frame_bytes` leaves at
    /// `b / frame_bytes` of the way through that window — and reading the
    /// position off the packetizer is exact, where counting packets and
    /// dividing would depend on how many segments each payload happened
    /// to pack.
    pub fn bytes_emitted(&self) -> usize {
        self.row as usize * self.row_bytes + self.row_offset
    }

    /// Builds the next payload into `buf`, greedily packing up to
    /// [`MAX_SRD_SEGMENTS`] row fragments within `payload_budget`. Returns
    /// `Ok(None)` once the frame is exhausted.
    ///
    /// `ext_seq` is the caller's **32-bit** sequence number for this
    /// payload (2110-20 payloads don't own sequencing; that's session
    /// state the caller/stream-engine tracks). RFC 4175 splits that one
    /// number across two fields — the RTP header carries the low 16 bits
    /// and this payload's Extended Sequence Number carries the high 16 —
    /// and the split is done here rather than by the caller.
    ///
    /// It used to be the caller's: this took the high half already
    /// shifted, and S-03 found the viewer's synthetic generator passing a
    /// constant `0` for it while advancing the RTP header underneath.
    /// The number a receiver rebuilds from the pair then sawed back to
    /// zero every 65,536 packets, which `FrameAssembler` reads as a sender
    /// restart: a damaged frame roughly every 18 at 1080p60, with every
    /// loss counter reading a perfect zero. Five more call sites held the
    /// same latent bug. Taking the whole counter is what makes that
    /// mistake unspellable — pass the same value the RTP header's
    /// `sequence_number` is taken from, and both halves are right by
    /// construction.
    pub fn next_into(
        &mut self,
        ext_seq: u32,
        buf: &mut [u8],
    ) -> Result<Option<PacketizedPayload>, ScanlineError> {
        if self.is_done() {
            return Ok(None);
        }

        let mut segments = [SrdSegment::default(); MAX_SRD_SEGMENTS];
        let mut count = 0usize;
        let mut used = EXT_SEQ_NUM_LEN;

        while count < MAX_SRD_SEGMENTS && self.row < self.height {
            let remaining = self.payload_budget.saturating_sub(used + SRD_HEADER_LEN);
            if remaining < PGROUP_BYTES {
                break;
            }
            let row_remaining = self.row_bytes - self.row_offset;
            let max_by_budget = (remaining / PGROUP_BYTES) * PGROUP_BYTES;
            let take = row_remaining.min(max_by_budget);
            if take == 0 {
                break;
            }

            let row_start = self.row as usize * self.row_bytes;
            let data = &self.frame[row_start + self.row_offset..row_start + self.row_offset + take];
            let pixel_offset = (self.row_offset / PGROUP_BYTES * 2) as u16;

            segments[count] = SrdSegment {
                row_number: self.row as u16,
                field: self.field,
                pixel_offset,
                data,
            };
            count += 1;
            used += SRD_HEADER_LEN + take;

            self.row_offset += take;
            if self.row_offset == self.row_bytes {
                self.row += 1;
                self.row_offset = 0;
            }
        }

        let len = srd::build_into(buf, (ext_seq >> 16) as u16, &segments[..count])?;
        Ok(Some(PacketizedPayload {
            len,
            is_last: self.is_done(),
        }))
    }
}

/// Places parsed SRD segments into a caller-provided row-major frame buffer
/// by declared geometry. Placement only: no sequence tracking, no loss
/// handling, no reassembly-completeness tracking.
pub struct Depacketizer {
    height: u32,
    row_bytes: usize,
}

impl Depacketizer {
    pub fn new(width: u32, height: u32) -> Result<Self, ScanlineError> {
        let row_bytes = validate_geometry(width, height)?;
        Ok(Self { height, row_bytes })
    }

    /// Copies each segment's data into `frame` at `(row_number,
    /// pixel_offset)`. `frame` must be exactly `height * row_bytes(width)`
    /// bytes. Fails on the first out-of-bounds segment with a typed error
    /// carrying its index; segments placed before the failing one remain
    /// written (caller-provided buffer, no rollback).
    pub fn place(&self, segments: &[SrdSegment], frame: &mut [u8]) -> Result<(), ScanlineError> {
        let needed = self.row_bytes * self.height as usize;
        if frame.len() < needed {
            return Err(ScanlineError::FrameBufferTooSmall {
                needed,
                available: frame.len(),
            });
        }
        for (i, seg) in segments.iter().enumerate() {
            if seg.row_number as u32 >= self.height {
                return Err(ScanlineError::SegmentRowOutOfBounds {
                    segment: i,
                    row: seg.row_number,
                    height: self.height,
                });
            }
            if seg.pixel_offset % 2 != 0 {
                return Err(ScanlineError::SegmentOffsetUnaligned {
                    segment: i,
                    pixel_offset: seg.pixel_offset,
                });
            }
            if seg.data.len() % PGROUP_BYTES != 0 {
                return Err(ScanlineError::SegmentLengthUnaligned {
                    segment: i,
                    len: seg.data.len(),
                });
            }
            let offset = seg.pixel_offset as usize / 2 * PGROUP_BYTES;
            let end = offset + seg.data.len();
            if end > self.row_bytes {
                return Err(ScanlineError::SegmentOverrunsRow {
                    segment: i,
                    row: seg.row_number,
                    offset,
                    len: seg.data.len(),
                    row_bytes: self.row_bytes,
                });
            }
            let row_start = seg.row_number as usize * self.row_bytes;
            frame[row_start + offset..row_start + end].copy_from_slice(seg.data);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::srd::SrdSegment;

    /// A sender schedules departures by position in the image, so the
    /// progress reading has to advance by exactly the pixel bytes each
    /// payload carried — including across a row boundary, where a payload
    /// may carry the tail of one row and the head of the next.
    #[test]
    fn bytes_emitted_tracks_the_position_in_the_frame() {
        let frame = vec![7u8; frame_bytes(64, 4).unwrap()];
        let total = frame.len();
        // A budget that does not divide the 160-byte row, so payloads
        // straddle rows and pack several segments.
        let mut p = Packetizer::new(64, 4, false, &frame, 128).unwrap();
        assert_eq!(p.bytes_emitted(), 0);

        let mut buf = [0u8; 128];
        let mut previous = 0usize;
        while let Some(_built) = p.next_into(0, &mut buf).unwrap() {
            let now = p.bytes_emitted();
            assert!(now > previous, "no progress: {previous} -> {now}");
            previous = now;
        }
        assert_eq!(p.bytes_emitted(), total, "the whole frame was emitted");
        assert!(p.is_done());
    }

    /// Hand-built two-row frame (4 pixels/row -> 2 pgroups/row -> 10 bytes/row),
    /// packetized with a budget too small for a whole row so the second row
    /// splits across two payloads. Bytes checked in as golden data.
    #[test]
    fn golden_two_row_frame_with_split_row() {
        let row0: [u8; 10] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        let row1: [u8; 10] = [10, 11, 12, 13, 14, 15, 16, 17, 18, 19];
        let mut frame = Vec::new();
        frame.extend_from_slice(&row0);
        frame.extend_from_slice(&row1);

        // Budget fits: ext_seq(2) + one SRD header(6) + one pgroup(5) = 13,
        // forcing each payload to carry exactly one pgroup (5 bytes).
        let budget = 13;
        let mut packetizer = Packetizer::new(4, 2, false, &frame, budget).unwrap();

        let mut payloads: Vec<Vec<u8>> = Vec::new();
        let mut buf = [0u8; 64];
        // One whole 16-bit period per payload, so the *high* half — the
        // field this vector pins — still reads 0, 1, 2, 3. The golden
        // bytes below are unchanged from when the caller did the shift
        // itself, which is the point: the split moved, the wire did not.
        let mut seq = 0u32;
        while let Some(p) = packetizer.next_into(seq, &mut buf).unwrap() {
            payloads.push(buf[..p.len].to_vec());
            seq = seq.wrapping_add(1 << 16);
        }

        // 2 rows * 2 pgroups/row = 4 payloads, one pgroup each.
        assert_eq!(payloads.len(), 4);

        // Golden bytes for the first payload: ext_seq=0, SRD(len=5,F=0,row=0,C=0,offset=0), data=row0[0..5]
        assert_eq!(
            payloads[0],
            vec![
                0x00, 0x00, // ext seq num
                0x00, 0x05, // length
                0x00, 0x00, // F=0, row=0
                0x00, 0x00, // C=0, offset=0
                0, 1, 2, 3, 4, // row0 pgroup 0
            ]
        );
        // Second payload: row0's second pgroup, offset=2 pixels.
        assert_eq!(
            payloads[1],
            vec![0x00, 0x01, 0x00, 0x05, 0x00, 0x00, 0x00, 0x02, 5, 6, 7, 8, 9,]
        );
        // Third payload: row1 first pgroup.
        assert_eq!(
            payloads[2],
            vec![0x00, 0x02, 0x00, 0x05, 0x00, 0x01, 0x00, 0x00, 10, 11, 12, 13, 14,]
        );
        // Fourth (last) payload: row1 second pgroup, marks end of frame.
        assert_eq!(
            payloads[3],
            vec![0x00, 0x03, 0x00, 0x05, 0x00, 0x01, 0x00, 0x02, 15, 16, 17, 18, 19,]
        );

        // Every payload re-parses cleanly.
        for p in &payloads {
            srd::parse(p).unwrap();
        }

        // Depacketize back into a frame buffer and compare.
        let mut out = vec![0u8; frame.len()];
        let dep = Depacketizer::new(4, 2).unwrap();
        for p in &payloads {
            let parsed = srd::parse(p).unwrap();
            dep.place(parsed.segments(), &mut out).unwrap();
        }
        assert_eq!(out, frame);
    }

    #[test]
    fn invalid_width_is_error_not_panic() {
        let frame = [0u8; 10];
        let err = Packetizer::new(3, 1, false, &frame, 100).unwrap_err();
        assert_eq!(err, ScanlineError::InvalidWidth { width: 3 });
    }

    #[test]
    fn invalid_height_is_error_not_panic() {
        let frame = [0u8; 10];
        let err = Packetizer::new(4, 0, false, &frame, 100).unwrap_err();
        assert_eq!(err, ScanlineError::InvalidHeight { height: 0 });
    }

    #[test]
    fn frame_length_mismatch_is_error_not_panic() {
        let frame = [0u8; 9]; // needs 10 for 4x1
        let err = Packetizer::new(4, 1, false, &frame, 100).unwrap_err();
        assert_eq!(
            err,
            ScanlineError::FrameLengthMismatch {
                expected: 10,
                actual: 9
            }
        );
    }

    #[test]
    fn payload_budget_too_small_is_error_not_panic() {
        let frame = [0u8; 10];
        let err = Packetizer::new(4, 1, false, &frame, 5).unwrap_err();
        assert_eq!(
            err,
            ScanlineError::PayloadBudgetTooSmall {
                budget: 5,
                min: EXT_SEQ_NUM_LEN + SRD_HEADER_LEN + PGROUP_BYTES
            }
        );
    }

    #[test]
    fn place_row_out_of_bounds_is_error_not_panic() {
        let dep = Depacketizer::new(4, 1).unwrap();
        let mut frame = [0u8; 10];
        let seg = SrdSegment {
            row_number: 5,
            field: false,
            pixel_offset: 0,
            data: &[1, 2, 3, 4, 5],
        };
        let err = dep.place(&[seg], &mut frame).unwrap_err();
        assert_eq!(
            err,
            ScanlineError::SegmentRowOutOfBounds {
                segment: 0,
                row: 5,
                height: 1
            }
        );
    }

    #[test]
    fn place_unaligned_offset_is_error_not_panic() {
        let dep = Depacketizer::new(4, 1).unwrap();
        let mut frame = [0u8; 10];
        let seg = SrdSegment {
            row_number: 0,
            field: false,
            pixel_offset: 1, // odd: mid-pgroup, not representable
            data: &[1, 2, 3, 4, 5],
        };
        let err = dep.place(&[seg], &mut frame).unwrap_err();
        assert_eq!(
            err,
            ScanlineError::SegmentOffsetUnaligned {
                segment: 0,
                pixel_offset: 1
            }
        );
    }

    #[test]
    fn place_unaligned_length_is_error_not_panic() {
        let dep = Depacketizer::new(4, 1).unwrap();
        let mut frame = [0u8; 10];
        let seg = SrdSegment {
            row_number: 0,
            field: false,
            pixel_offset: 0,
            data: &[1, 2, 3], // not a multiple of PGROUP_BYTES
        };
        let err = dep.place(&[seg], &mut frame).unwrap_err();
        assert_eq!(
            err,
            ScanlineError::SegmentLengthUnaligned { segment: 0, len: 3 }
        );
    }

    #[test]
    fn place_overruns_row_is_error_not_panic() {
        let dep = Depacketizer::new(4, 1).unwrap();
        let mut frame = [0u8; 10];
        let seg = SrdSegment {
            row_number: 0,
            field: false,
            pixel_offset: 2, // second pgroup slot (offset 5 bytes)
            data: &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10], // 10 bytes overruns the 5 remaining
        };
        let err = dep.place(&[seg], &mut frame).unwrap_err();
        assert_eq!(
            err,
            ScanlineError::SegmentOverrunsRow {
                segment: 0,
                row: 0,
                offset: 5,
                len: 10,
                row_bytes: 10
            }
        );
    }

    #[test]
    fn place_frame_buffer_too_small_is_error_not_panic() {
        let dep = Depacketizer::new(4, 2).unwrap();
        let mut frame = [0u8; 10]; // needs 20 for 2 rows
        let seg = SrdSegment {
            row_number: 0,
            field: false,
            pixel_offset: 0,
            data: &[1, 2, 3, 4, 5],
        };
        let err = dep.place(&[seg], &mut frame).unwrap_err();
        assert_eq!(
            err,
            ScanlineError::FrameBufferTooSmall {
                needed: 20,
                available: 10
            }
        );
    }

    #[test]
    fn interlaced_field_bit_roundtrips() {
        let row: [u8; 5] = [1, 2, 3, 4, 5];
        let mut packetizer = Packetizer::new(2, 1, true, &row, 64).unwrap();
        let mut buf = [0u8; 64];
        let p = packetizer.next_into(0, &mut buf).unwrap().unwrap();
        let parsed = srd::parse(&buf[..p.len]).unwrap();
        assert!(parsed.segments()[0].field);
    }

    #[test]
    fn frame_1920x1080_roundtrips_at_wire_typical_budget() {
        roundtrip_frame(1920, 1080, 1428);
    }

    #[test]
    fn frame_1920x1080_roundtrips_at_odd_budget() {
        roundtrip_frame(1920, 1080, 977);
    }

    fn roundtrip_frame(width: u32, height: u32, budget: usize) {
        let rb = row_bytes(width).unwrap();
        let mut frame = vec![0u8; rb * height as usize];
        for (i, b) in frame.iter_mut().enumerate() {
            *b = (i % 256) as u8;
        }

        let mut packetizer = Packetizer::new(width, height, false, &frame, budget).unwrap();
        let mut out = vec![0u8; frame.len()];
        let dep = Depacketizer::new(width, height).unwrap();
        let mut buf = vec![0u8; budget.max(64)];
        let mut seq = 0u32;
        let mut saw_last = false;
        while let Some(p) = packetizer.next_into(seq, &mut buf).unwrap() {
            let parsed = srd::parse(&buf[..p.len]).unwrap();
            dep.place(parsed.segments(), &mut out).unwrap();
            saw_last = p.is_last;
            seq = seq.wrapping_add(1);
        }
        assert!(saw_last);
        assert_eq!(out, frame);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        /// packetize -> depacketize reconstructs the frame exactly for
        /// arbitrary geometry and payload budgets, and every intermediate
        /// payload re-parses cleanly.
        #[test]
        fn packetize_depacketize_roundtrip(
            width in (1u32..=2048).prop_map(|w| w * 2),
            height in 1u32..=64,
            budget in 600usize..=1460,
            seed in any::<u8>(),
        ) {
            let rb = row_bytes(width).unwrap();
            let mut frame = vec![0u8; rb * height as usize];
            for (i, b) in frame.iter_mut().enumerate() {
                *b = ((i as u32).wrapping_add(seed as u32) % 256) as u8;
            }

            let mut packetizer = Packetizer::new(width, height, false, &frame, budget).unwrap();
            let mut out = vec![0u8; frame.len()];
            let dep = Depacketizer::new(width, height).unwrap();
            let mut buf = vec![0u8; budget];
            let mut seq = 0u32;
            let mut saw_last = false;
            while let Some(p) = packetizer.next_into(seq, &mut buf).unwrap() {
                prop_assert!(p.len <= budget);
                let parsed = srd::parse(&buf[..p.len]).unwrap();
                dep.place(parsed.segments(), &mut out).unwrap();
                saw_last = p.is_last;
                seq = seq.wrapping_add(1);
            }
            prop_assert!(saw_last);
            prop_assert_eq!(out, frame);
        }
    }
}
