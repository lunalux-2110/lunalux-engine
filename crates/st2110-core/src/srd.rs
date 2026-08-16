//! ST 2110-20 payload header: RFC 4175 §4.2 Sample Row Data (SRD) framing.
//!
//! Every 2110-20 RTP payload starts with a 16-bit Extended Sequence Number,
//! followed by one or more chained SRD headers (one per scan-line fragment
//! carried in the packet — RFC 4175 sets no protocol limit, though this
//! crate's own builder never chains more than [`MAX_SRD_SEGMENTS`] and
//! [`parse`] stops liberally accepting more at [`MAX_PARSE_SRD_SEGMENTS`]),
//! followed by the pixel data for each SRD in header order.
//!
//! ```text
//! byte:    0        1
//!        +--------+--------+
//!        |  Extended Sequence Number (16b)  |   once per payload
//!        +--------+--------+
//!
//! Then 1..=3 SRD headers, 6 bytes each, chained while C=1:
//!
//! byte:    0        1        2        3        4        5
//!        +--------+--------+--------+--------+--------+--------+
//!        |   SRD Length (16b)       |F| Row Number (15b)      |C| Offset (15b)         |
//!        +--------+--------+--------+--------+--------+--------+
//!         \______________________/ \_/\____________________/ \_/\____________________/
//!            length in octets        F      row number          C       offset
//!            of this SRD's data    (bit)   (15 bits, MSB-first) (bit)  (15 bits, MSB-
//!            (not counting header)                                    first, pixels)
//! ```
//!
//! `F` marks which field a row belongs to for interlaced video; `C` set on a
//! header means another 6-byte SRD header follows immediately (no data yet).
//! `C` clear on a header means its data, and the data of every prior chained
//! SRD in this payload, follows immediately after the last header, each
//! `Length` bytes long, concatenated in header order.

use thiserror::Error;

/// Max SRD headers [`build_into`] will chain into one payload. RFC 4175 sets
/// no protocol limit here, but this crate's only builder
/// ([`crate::scanline::Packetizer`]) never needs more than 3 fragments per
/// packet at any sane MTU/geometry combination, so the build side keeps this
/// tight cap. The *parse* side must be liberal (see [`MAX_PARSE_SRD_SEGMENTS`]).
pub const MAX_SRD_SEGMENTS: usize = 3;

/// Max SRD headers [`parse`] will chain-follow in one payload before giving
/// up with [`SrdParseError::TooManySegments`].
///
/// RFC 4175 §4.2 sets **no** protocol limit on chained SRDs — a sender using
/// a small pixel format (e.g. narrow, low-resolution formats) can legally
/// pack many short rows into one packet. Receivers must be liberal, so this
/// is a generous engineering cap (bounds the fixed-size array [`Srd`] parses
/// into, keeping this module allocation-free) rather than a protocol limit.
/// 64 comfortably covers every real-world packing this project expects to
/// see; a payload chaining more than that is almost certainly corrupt.
pub const MAX_PARSE_SRD_SEGMENTS: usize = 64;

/// Wire size of one SRD header, in bytes.
pub const SRD_HEADER_LEN: usize = 6;

/// Wire size of the Extended Sequence Number field, in bytes.
pub const EXT_SEQ_NUM_LEN: usize = 2;

/// Largest value the 15-bit Row Number / Offset fields can hold.
pub const MAX_15BIT: u16 = 0x7FFF;

/// One SRD header plus its borrowed data slice.
///
/// `row_number` and `pixel_offset` occupy the low 15 bits of their `u16`
/// (`0..=MAX_15BIT`); `pixel_offset` is in **pixels** from the start of the
/// scan line (per RFC 4175 §4.2), not bytes — callers that pack pixels into
/// pgroups (`crate::pgroup`) must convert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SrdSegment<'a> {
    /// Scan line number this fragment belongs to.
    pub row_number: u16,
    /// Field Identification bit: which field of interlaced video, if any.
    pub field: bool,
    /// Offset of this fragment's first pixel within the scan line, in pixels.
    pub pixel_offset: u16,
    /// This fragment's pixel data, exactly `SRD Length` bytes.
    pub data: &'a [u8],
}

/// A parsed 2110-20 payload: the extended sequence number and 1..=64 SRD
/// segments (see [`MAX_PARSE_SRD_SEGMENTS`]), each borrowing its data from
/// the input slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Srd<'a> {
    pub ext_seq_num: u16,
    segments: [SrdSegment<'a>; MAX_PARSE_SRD_SEGMENTS],
    segment_count: u8,
}

impl<'a> Srd<'a> {
    /// The 1..=[`MAX_PARSE_SRD_SEGMENTS`] parsed SRD segments, in wire order.
    pub fn segments(&self) -> &[SrdSegment<'a>] {
        &self.segments[..self.segment_count as usize]
    }
}

/// Errors from [`parse`]. Every variant carries the byte offset the problem
/// was found at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SrdParseError {
    #[error("payload too short: {len} bytes, need at least {needed}")]
    TooShort { len: usize, needed: usize },
    #[error(
        "truncated SRD header at byte {at}: need {SRD_HEADER_LEN} bytes, {available} available"
    )]
    TruncatedHeader { at: usize, available: usize },
    #[error("SRD chain at byte {at} exceeds engineering cap of {MAX_PARSE_SRD_SEGMENTS} segments")]
    TooManySegments { at: usize },
    #[error("SRD data at byte {at} overruns payload: need {needed} bytes, {available} available")]
    TruncatedData {
        at: usize,
        needed: usize,
        available: usize,
    },
}

/// Parses the Extended Sequence Number and chained SRD headers out of
/// `bytes`, slicing each segment's data (zero-copy) from what follows the
/// last header.
pub fn parse(bytes: &[u8]) -> Result<Srd<'_>, SrdParseError> {
    if bytes.len() < EXT_SEQ_NUM_LEN {
        return Err(SrdParseError::TooShort {
            len: bytes.len(),
            needed: EXT_SEQ_NUM_LEN,
        });
    }
    let ext_seq_num = u16::from_be_bytes([bytes[0], bytes[1]]);

    let mut lengths = [0u16; MAX_PARSE_SRD_SEGMENTS];
    let mut segments = [SrdSegment::default(); MAX_PARSE_SRD_SEGMENTS];
    let mut count = 0usize;
    let mut cursor = EXT_SEQ_NUM_LEN;

    loop {
        if count == MAX_PARSE_SRD_SEGMENTS {
            return Err(SrdParseError::TooManySegments { at: cursor });
        }
        if bytes.len() < cursor + SRD_HEADER_LEN {
            return Err(SrdParseError::TruncatedHeader {
                at: cursor,
                available: bytes.len() - cursor,
            });
        }
        let length = u16::from_be_bytes([bytes[cursor], bytes[cursor + 1]]);
        let b2 = bytes[cursor + 2];
        let b3 = bytes[cursor + 3];
        let field = b2 & 0x80 != 0;
        let row_number = (((b2 & 0x7F) as u16) << 8) | b3 as u16;
        let b4 = bytes[cursor + 4];
        let b5 = bytes[cursor + 5];
        let continuation = b4 & 0x80 != 0;
        let pixel_offset = (((b4 & 0x7F) as u16) << 8) | b5 as u16;
        cursor += SRD_HEADER_LEN;

        lengths[count] = length;
        segments[count] = SrdSegment {
            row_number,
            field,
            pixel_offset,
            data: &[],
        };
        count += 1;

        if !continuation {
            break;
        }
    }

    let mut data_cursor = cursor;
    for i in 0..count {
        let len = lengths[i] as usize;
        if bytes.len() < data_cursor + len {
            return Err(SrdParseError::TruncatedData {
                at: data_cursor,
                needed: len,
                available: bytes.len() - data_cursor,
            });
        }
        segments[i].data = &bytes[data_cursor..data_cursor + len];
        data_cursor += len;
    }

    Ok(Srd {
        ext_seq_num,
        segments,
        segment_count: count as u8,
    })
}

/// Errors from [`build_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SrdBuildError {
    #[error("must chain 1..={MAX_SRD_SEGMENTS} SRD segments, got 0")]
    EmptySegments,
    #[error("segment count {count} exceeds max {MAX_SRD_SEGMENTS}")]
    TooManySegments { count: usize },
    #[error("segment {index}: row_number {value} exceeds 15-bit range (max {MAX_15BIT})")]
    RowNumberOutOfRange { index: usize, value: u16 },
    #[error("segment {index}: pixel_offset {value} exceeds 15-bit range (max {MAX_15BIT})")]
    OffsetOutOfRange { index: usize, value: u16 },
    #[error("segment {index}: data length {len} exceeds 16-bit SRD Length field (max {max})")]
    SegmentTooLong {
        index: usize,
        len: usize,
        max: usize,
    },
    #[error("buffer too small: need {needed} bytes, have {available}")]
    BufferTooSmall { needed: usize, available: usize },
}

/// Builds a 2110-20 payload (Extended Sequence Number, chained SRD headers,
/// concatenated segment data) into `buf`, returning the total bytes
/// written. `segments` must have between 1 and [`MAX_SRD_SEGMENTS`] entries;
/// the `C` bit is set on all but the last.
///
/// No heap allocation: `buf` must be caller-provided and large enough, or
/// this returns [`SrdBuildError::BufferTooSmall`].
pub fn build_into(
    buf: &mut [u8],
    ext_seq_num: u16,
    segments: &[SrdSegment],
) -> Result<usize, SrdBuildError> {
    if segments.is_empty() {
        return Err(SrdBuildError::EmptySegments);
    }
    if segments.len() > MAX_SRD_SEGMENTS {
        return Err(SrdBuildError::TooManySegments {
            count: segments.len(),
        });
    }
    for (i, seg) in segments.iter().enumerate() {
        if seg.row_number > MAX_15BIT {
            return Err(SrdBuildError::RowNumberOutOfRange {
                index: i,
                value: seg.row_number,
            });
        }
        if seg.pixel_offset > MAX_15BIT {
            return Err(SrdBuildError::OffsetOutOfRange {
                index: i,
                value: seg.pixel_offset,
            });
        }
        if seg.data.len() > u16::MAX as usize {
            return Err(SrdBuildError::SegmentTooLong {
                index: i,
                len: seg.data.len(),
                max: u16::MAX as usize,
            });
        }
    }

    let headers_len = segments.len() * SRD_HEADER_LEN;
    let data_len: usize = segments.iter().map(|s| s.data.len()).sum();
    let total = EXT_SEQ_NUM_LEN + headers_len + data_len;
    if buf.len() < total {
        return Err(SrdBuildError::BufferTooSmall {
            needed: total,
            available: buf.len(),
        });
    }

    buf[0..2].copy_from_slice(&ext_seq_num.to_be_bytes());
    let mut cursor = EXT_SEQ_NUM_LEN;
    for (i, seg) in segments.iter().enumerate() {
        let continuation = i + 1 < segments.len();
        buf[cursor..cursor + 2].copy_from_slice(&(seg.data.len() as u16).to_be_bytes());
        let f_bit = if seg.field { 0x80 } else { 0 };
        let row_hi = ((seg.row_number >> 8) as u8) & 0x7F;
        buf[cursor + 2] = f_bit | row_hi;
        buf[cursor + 3] = (seg.row_number & 0xFF) as u8;
        let c_bit = if continuation { 0x80 } else { 0 };
        let off_hi = ((seg.pixel_offset >> 8) as u8) & 0x7F;
        buf[cursor + 4] = c_bit | off_hi;
        buf[cursor + 5] = (seg.pixel_offset & 0xFF) as u8;
        cursor += SRD_HEADER_LEN;
    }
    for seg in segments {
        buf[cursor..cursor + seg.data.len()].copy_from_slice(seg.data);
        cursor += seg.data.len();
    }

    Ok(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_single_segment() {
        // ext_seq=0x0001, SRD: length=4, F=0, row=0, C=0, offset=0, data=[0xAA,0xBB,0xCC,0xDD]
        let bytes = [
            0x00, 0x01, // ext seq num
            0x00, 0x04, // length
            0x00, 0x00, // F=0, row=0
            0x00, 0x00, // C=0, offset=0
            0xAA, 0xBB, 0xCC, 0xDD,
        ];
        let srd = parse(&bytes).unwrap();
        assert_eq!(srd.ext_seq_num, 1);
        assert_eq!(srd.segments().len(), 1);
        let seg = srd.segments()[0];
        assert_eq!(seg.row_number, 0);
        assert!(!seg.field);
        assert_eq!(seg.pixel_offset, 0);
        assert_eq!(seg.data, &[0xAA, 0xBB, 0xCC, 0xDD]);
    }

    #[test]
    fn golden_two_chained_segments() {
        // ext_seq=0, SRD0: len=2,F=1,row=5,C=1,offset=0 data=[0x01,0x02]
        // SRD1: len=3,F=0,row=6,C=0,offset=10 data=[0x03,0x04,0x05]
        let bytes = [
            0x00, 0x00, // ext seq num
            0x00, 0x02, 0x80, 0x05, 0x80, 0x00, // SRD0 header (F=1, row=5, C=1, offset=0)
            0x00, 0x03, 0x00, 0x06, 0x00, 0x0A, // SRD1 header (F=0, row=6, C=0, offset=10)
            0x01, 0x02, // SRD0 data
            0x03, 0x04, 0x05, // SRD1 data
        ];
        let srd = parse(&bytes).unwrap();
        assert_eq!(srd.segments().len(), 2);
        assert_eq!(
            srd.segments()[0],
            SrdSegment {
                row_number: 5,
                field: true,
                pixel_offset: 0,
                data: &[0x01, 0x02],
            }
        );
        assert_eq!(
            srd.segments()[1],
            SrdSegment {
                row_number: 6,
                field: false,
                pixel_offset: 10,
                data: &[0x03, 0x04, 0x05],
            }
        );
    }

    #[test]
    fn malformed_too_short_is_error_not_panic() {
        let bytes = [0x00];
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            SrdParseError::TooShort {
                len: 1,
                needed: EXT_SEQ_NUM_LEN
            }
        );
    }

    #[test]
    fn malformed_truncated_header_is_error_not_panic() {
        let bytes = [0x00, 0x00, 0x00, 0x04, 0x00]; // 3 bytes of a 6-byte header
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            SrdParseError::TruncatedHeader {
                at: EXT_SEQ_NUM_LEN,
                available: 3
            }
        );
    }

    #[test]
    fn malformed_too_many_segments_is_error_not_panic() {
        // MAX_PARSE_SRD_SEGMENTS headers all with C=1, chaining one more
        // that never arrives.
        let mut bytes = vec![0x00, 0x00];
        for _ in 0..MAX_PARSE_SRD_SEGMENTS {
            bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x80, 0x00]); // len=0,F=0,row=0,C=1,offset=0
        }
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            SrdParseError::TooManySegments {
                at: EXT_SEQ_NUM_LEN + MAX_PARSE_SRD_SEGMENTS * SRD_HEADER_LEN
            }
        );
    }

    #[test]
    fn golden_liberal_parse_accepts_more_than_three_chained_segments() {
        // RFC 4175 sets no chain limit; a small pixel format can legally
        // pack many short row fragments into one payload. This exercises
        // exactly MAX_PARSE_SRD_SEGMENTS chained headers (one more than the
        // old cap of 3), each with 1 byte of data, and expects a clean
        // parse (the relaxed M1-04 parse-side cap).
        let mut bytes = vec![0x00, 0x00];
        for i in 0..MAX_PARSE_SRD_SEGMENTS {
            let continuation = i + 1 < MAX_PARSE_SRD_SEGMENTS;
            let c_bit = if continuation { 0x80 } else { 0x00 };
            bytes.extend_from_slice(&[0x00, 0x01, 0x00, 0x00, c_bit, 0x00]); // len=1,F=0,row=0,offset=0
        }
        for i in 0..MAX_PARSE_SRD_SEGMENTS {
            bytes.push(i as u8);
        }
        let srd = parse(&bytes).unwrap();
        assert_eq!(srd.segments().len(), MAX_PARSE_SRD_SEGMENTS);
        for (i, seg) in srd.segments().iter().enumerate() {
            assert_eq!(seg.data, &[i as u8]);
        }
    }

    #[test]
    fn malformed_truncated_data_is_error_not_panic() {
        // length=10 declared but only 2 bytes of data present.
        let bytes = [0x00, 0x00, 0x00, 0x0A, 0x00, 0x00, 0x00, 0x00, 0xAA, 0xBB];
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            SrdParseError::TruncatedData {
                at: EXT_SEQ_NUM_LEN + SRD_HEADER_LEN,
                needed: 10,
                available: 2
            }
        );
    }

    #[test]
    fn build_then_parse_roundtrip() {
        let segments = [
            SrdSegment {
                row_number: 100,
                field: false,
                pixel_offset: 0,
                data: &[1, 2, 3, 4, 5],
            },
            SrdSegment {
                row_number: 101,
                field: true,
                pixel_offset: 8,
                data: &[6, 7, 8, 9, 10],
            },
        ];
        let mut buf = [0u8; 64];
        let n = build_into(&mut buf, 0x1234, &segments).unwrap();
        let srd = parse(&buf[..n]).unwrap();
        assert_eq!(srd.ext_seq_num, 0x1234);
        assert_eq!(srd.segments(), &segments);
    }

    #[test]
    fn build_empty_segments_is_error_not_panic() {
        let mut buf = [0u8; 64];
        let err = build_into(&mut buf, 0, &[]).unwrap_err();
        assert_eq!(err, SrdBuildError::EmptySegments);
    }

    #[test]
    fn build_too_many_segments_is_error_not_panic() {
        let seg = SrdSegment {
            row_number: 0,
            field: false,
            pixel_offset: 0,
            data: &[],
        };
        let segments = [seg; MAX_SRD_SEGMENTS + 1];
        let mut buf = [0u8; 64];
        let err = build_into(&mut buf, 0, &segments).unwrap_err();
        assert_eq!(
            err,
            SrdBuildError::TooManySegments {
                count: MAX_SRD_SEGMENTS + 1
            }
        );
    }

    #[test]
    fn build_row_number_out_of_range_is_error_not_panic() {
        let seg = SrdSegment {
            row_number: MAX_15BIT + 1,
            field: false,
            pixel_offset: 0,
            data: &[],
        };
        let mut buf = [0u8; 64];
        let err = build_into(&mut buf, 0, &[seg]).unwrap_err();
        assert_eq!(
            err,
            SrdBuildError::RowNumberOutOfRange {
                index: 0,
                value: MAX_15BIT + 1
            }
        );
    }

    #[test]
    fn build_buffer_too_small_is_error_not_panic() {
        let seg = SrdSegment {
            row_number: 0,
            field: false,
            pixel_offset: 0,
            data: &[1, 2, 3],
        };
        let mut buf = [0u8; 4]; // needs 2 + 6 + 3 = 11
        let err = build_into(&mut buf, 0, &[seg]).unwrap_err();
        assert_eq!(
            err,
            SrdBuildError::BufferTooSmall {
                needed: 11,
                available: 4
            }
        );
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    fn segment_strategy() -> impl Strategy<Value = (u16, bool, u16, Vec<u8>)> {
        (
            0u16..=MAX_15BIT,
            any::<bool>(),
            0u16..=MAX_15BIT,
            prop::collection::vec(any::<u8>(), 0..32),
        )
    }

    proptest! {
        /// build . parse is identity for arbitrary in-range 1..=3 segment chains.
        #[test]
        fn build_parse_roundtrip(
            ext_seq_num in any::<u16>(),
            segs in prop::collection::vec(segment_strategy(), 1..=MAX_SRD_SEGMENTS),
        ) {
            let owned: Vec<(u16, bool, u16, Vec<u8>)> = segs;
            let segments: Vec<SrdSegment> = owned
                .iter()
                .map(|(row_number, field, pixel_offset, data)| SrdSegment {
                    row_number: *row_number,
                    field: *field,
                    pixel_offset: *pixel_offset,
                    data,
                })
                .collect();
            let mut buf = vec![0u8; EXT_SEQ_NUM_LEN + MAX_SRD_SEGMENTS * SRD_HEADER_LEN + 32 * MAX_SRD_SEGMENTS];
            let n = build_into(&mut buf, ext_seq_num, &segments).unwrap();
            let parsed = parse(&buf[..n]).unwrap();
            prop_assert_eq!(parsed.ext_seq_num, ext_seq_num);
            prop_assert_eq!(parsed.segments(), segments.as_slice());
        }
    }
}
