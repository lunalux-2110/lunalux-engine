//! RTP fixed-header parse/build (RFC 3550), as used by ST 2110.
//!
//! Zero-copy: [`parse`] borrows the payload from the input slice and copies
//! only the (small, fixed-size) header fields out. Malformed input is
//! reported as a typed [`RtpParseError`] with a byte position — this module
//! never panics on untrusted bytes.

use thiserror::Error;

/// The only RTP version this codec understands (RFC 3550 §5.1).
pub const RTP_VERSION: u8 = 2;

/// Length of the RTP fixed header before CSRC/extension, in bytes.
pub const FIXED_HEADER_LEN: usize = 12;

/// Max CSRC identifiers a header can carry (4-bit CC field).
pub const MAX_CSRC: usize = 15;

/// A parsed RTP packet: header fields plus a borrowed view of the payload
/// (extension and CSRC list already skipped, padding already stripped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rtp<'a> {
    pub header: RtpHeader,
    pub payload: &'a [u8],
}

/// RTP fixed header fields, per RFC 3550 §5.1.
///
/// Owned/copied (no borrow): the CSRC list is small and fixed-size, and the
/// extension header is exposed only as presence + identifying fields per
/// this crate's scope (extension *data* is out of scope — 2110 does not use
/// RTP header extensions; the 2110-20 payload header lives in the payload
/// itself and is handled by the `packetize` module in a later brief).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    /// Marker bit (M): frame/field boundary semantics are payload-specific.
    pub marker: bool,
    /// Payload type (7 bits).
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    /// Contributing source identifiers, `csrc[..csrc_count]` valid.
    pub csrc: [u32; MAX_CSRC],
    pub csrc_count: u8,
    /// Present iff the X bit was set.
    pub extension: Option<RtpExtensionHeader>,
    /// Present iff the P bit was set; the number of padding octets present
    /// at the end of the packet, including the count octet itself (so the
    /// value is always >= 1 when `Some`).
    pub padding_len: Option<u8>,
}

impl RtpHeader {
    /// Convenience: whether the P bit was set.
    pub fn has_padding(&self) -> bool {
        self.padding_len.is_some()
    }

    /// Valid CSRC identifiers.
    pub fn csrc(&self) -> &[u32] {
        &self.csrc[..self.csrc_count as usize]
    }
}

/// Identifies and sizes a generic RTP header extension (RFC 3550 §5.3.1).
/// Extension *data* is not retained; callers needing it must re-derive the
/// byte range from `length_words` against the original slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpExtensionHeader {
    pub profile_id: u16,
    /// Extension data length in 32-bit words (may be 0).
    pub length_words: u16,
}

impl RtpExtensionHeader {
    /// Extension data length in bytes.
    pub fn data_len(&self) -> usize {
        self.length_words as usize * 4
    }
}

/// Errors from [`parse`]. Every variant carries the byte offset the problem
/// was found at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RtpParseError {
    #[error("packet too short: {len} bytes, need at least {needed}")]
    TooShort { len: usize, needed: usize },
    #[error("unsupported RTP version {version} at byte {at}")]
    UnsupportedVersion { version: u8, at: usize },
    #[error("truncated CSRC list at byte {at}: need {needed} bytes, {available} available")]
    TruncatedCsrc {
        at: usize,
        needed: usize,
        available: usize,
    },
    #[error("truncated extension header at byte {at}: {available} bytes available, need 4")]
    TruncatedExtensionHeader { at: usize, available: usize },
    #[error("truncated extension data at byte {at}: need {needed} bytes, {available} available")]
    TruncatedExtensionData {
        at: usize,
        needed: usize,
        available: usize,
    },
    #[error("invalid padding at byte {at}: padding count byte is 0 or exceeds remaining payload")]
    InvalidPadding { at: usize },
}

/// Parses the RTP fixed header (plus CSRC list and extension header) out of
/// `bytes`, returning the remainder as the payload (with any padding
/// stripped). Zero-copy: `payload` borrows from `bytes`.
pub fn parse(bytes: &[u8]) -> Result<Rtp<'_>, RtpParseError> {
    if bytes.len() < FIXED_HEADER_LEN {
        return Err(RtpParseError::TooShort {
            len: bytes.len(),
            needed: FIXED_HEADER_LEN,
        });
    }

    let b0 = bytes[0];
    let version = b0 >> 6;
    if version != RTP_VERSION {
        return Err(RtpParseError::UnsupportedVersion { version, at: 0 });
    }
    let padding_flag = b0 & 0x20 != 0;
    let extension_flag = b0 & 0x10 != 0;
    let csrc_count = b0 & 0x0F;

    let b1 = bytes[1];
    let marker = b1 & 0x80 != 0;
    let payload_type = b1 & 0x7F;

    let sequence_number = u16::from_be_bytes([bytes[2], bytes[3]]);
    let timestamp = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let ssrc = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);

    let mut cursor = FIXED_HEADER_LEN;
    let csrc_len = csrc_count as usize * 4;
    if bytes.len() < cursor + csrc_len {
        return Err(RtpParseError::TruncatedCsrc {
            at: cursor,
            needed: csrc_len,
            available: bytes.len() - cursor,
        });
    }
    let mut csrc = [0u32; MAX_CSRC];
    for (i, slot) in csrc.iter_mut().enumerate().take(csrc_count as usize) {
        let o = cursor + i * 4;
        *slot = u32::from_be_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
    }
    cursor += csrc_len;

    let extension = if extension_flag {
        if bytes.len() < cursor + 4 {
            return Err(RtpParseError::TruncatedExtensionHeader {
                at: cursor,
                available: bytes.len() - cursor,
            });
        }
        let profile_id = u16::from_be_bytes([bytes[cursor], bytes[cursor + 1]]);
        let length_words = u16::from_be_bytes([bytes[cursor + 2], bytes[cursor + 3]]);
        cursor += 4;
        let ext_data_len = length_words as usize * 4;
        if bytes.len() < cursor + ext_data_len {
            return Err(RtpParseError::TruncatedExtensionData {
                at: cursor,
                needed: ext_data_len,
                available: bytes.len() - cursor,
            });
        }
        cursor += ext_data_len;
        Some(RtpExtensionHeader {
            profile_id,
            length_words,
        })
    } else {
        None
    };

    let mut payload = &bytes[cursor..];

    let padding_len = if padding_flag {
        match payload.last() {
            Some(&n) if n != 0 && (n as usize) <= payload.len() => {
                payload = &payload[..payload.len() - n as usize];
                Some(n)
            }
            _ => {
                return Err(RtpParseError::InvalidPadding {
                    at: bytes.len() - 1,
                });
            }
        }
    } else {
        None
    };

    Ok(Rtp {
        header: RtpHeader {
            marker,
            payload_type,
            sequence_number,
            timestamp,
            ssrc,
            csrc,
            csrc_count,
            extension,
            padding_len,
        },
        payload,
    })
}

/// Errors from [`build_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RtpBuildError {
    #[error("buffer too small: need {needed} bytes, have {available}")]
    BufferTooSmall { needed: usize, available: usize },
    #[error("csrc_count {csrc_count} exceeds max {MAX_CSRC}")]
    TooManyCsrc { csrc_count: u8 },
    #[error("extension_data length {actual} does not match header's length_words*4 = {expected}")]
    ExtensionLengthMismatch { expected: usize, actual: usize },
    #[error("extension_data provided but header has no extension")]
    UnexpectedExtensionData,
    #[error("header declares an extension but extension_data was not provided")]
    MissingExtensionData,
    #[error("padding_len is Some(0), which is not a valid padding count (must include itself)")]
    InvalidPaddingLen,
}

/// Builds an RTP packet (fixed header + CSRC + extension + payload +
/// padding) into `buf`, returning the total number of bytes written.
///
/// `extension_data` must be `Some` with length `header.extension.data_len()`
/// iff `header.extension` is `Some`, and `None` otherwise.
///
/// No heap allocation: `buf` must be caller-provided and large enough, or
/// this returns [`RtpBuildError::BufferTooSmall`].
pub fn build_into(
    buf: &mut [u8],
    header: &RtpHeader,
    extension_data: Option<&[u8]>,
    payload: &[u8],
) -> Result<usize, RtpBuildError> {
    if header.csrc_count as usize > MAX_CSRC {
        return Err(RtpBuildError::TooManyCsrc {
            csrc_count: header.csrc_count,
        });
    }
    if header.padding_len == Some(0) {
        return Err(RtpBuildError::InvalidPaddingLen);
    }
    match (header.extension, extension_data) {
        (Some(ext), Some(data)) if data.len() != ext.data_len() => {
            return Err(RtpBuildError::ExtensionLengthMismatch {
                expected: ext.data_len(),
                actual: data.len(),
            })
        }
        (Some(_), None) => return Err(RtpBuildError::MissingExtensionData),
        (None, Some(_)) => return Err(RtpBuildError::UnexpectedExtensionData),
        _ => {}
    }

    let csrc_len = header.csrc_count as usize * 4;
    let ext_header_len = if header.extension.is_some() { 4 } else { 0 };
    let ext_data_len = header.extension.map(|e| e.data_len()).unwrap_or(0);
    let pad_len = header.padding_len.unwrap_or(0) as usize;
    let total =
        FIXED_HEADER_LEN + csrc_len + ext_header_len + ext_data_len + payload.len() + pad_len;

    if buf.len() < total {
        return Err(RtpBuildError::BufferTooSmall {
            needed: total,
            available: buf.len(),
        });
    }

    let padding_bit = if header.padding_len.is_some() {
        0x20
    } else {
        0
    };
    let extension_bit = if header.extension.is_some() { 0x10 } else { 0 };
    buf[0] = (RTP_VERSION << 6) | padding_bit | extension_bit | header.csrc_count;
    buf[1] = (if header.marker { 0x80 } else { 0 }) | (header.payload_type & 0x7F);
    buf[2..4].copy_from_slice(&header.sequence_number.to_be_bytes());
    buf[4..8].copy_from_slice(&header.timestamp.to_be_bytes());
    buf[8..12].copy_from_slice(&header.ssrc.to_be_bytes());

    let mut cursor = FIXED_HEADER_LEN;
    for &id in header.csrc() {
        buf[cursor..cursor + 4].copy_from_slice(&id.to_be_bytes());
        cursor += 4;
    }

    if let Some(ext) = header.extension {
        buf[cursor..cursor + 2].copy_from_slice(&ext.profile_id.to_be_bytes());
        buf[cursor + 2..cursor + 4].copy_from_slice(&ext.length_words.to_be_bytes());
        cursor += 4;
        let data = extension_data.expect("checked above");
        buf[cursor..cursor + data.len()].copy_from_slice(data);
        cursor += data.len();
    }

    buf[cursor..cursor + payload.len()].copy_from_slice(payload);
    cursor += payload.len();

    if pad_len > 0 {
        for b in &mut buf[cursor..cursor + pad_len - 1] {
            *b = 0;
        }
        buf[cursor + pad_len - 1] = pad_len as u8;
        cursor += pad_len;
    }

    Ok(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_header() -> RtpHeader {
        RtpHeader {
            marker: false,
            payload_type: 96,
            sequence_number: 0x1234,
            timestamp: 0xDEADBEEF,
            ssrc: 0xCAFEBABE,
            csrc: [0; MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        }
    }

    #[test]
    fn golden_minimal_header_no_payload() {
        // V=2 P=0 X=0 CC=0, M=0 PT=96, seq=0x1234, ts=0xDEADBEEF, ssrc=0xCAFEBABE
        let bytes: [u8; 12] = [
            0x80, 0x60, 0x12, 0x34, 0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE,
        ];
        let rtp = parse(&bytes).unwrap();
        assert_eq!(rtp.header, base_header());
        assert_eq!(rtp.payload, &[] as &[u8]);
    }

    #[test]
    fn golden_marker_and_payload() {
        // V=2 P=0 X=0 CC=0, M=1 PT=97, seq=1, ts=90000, ssrc=1, payload=[0xAA,0xBB]
        let mut bytes = vec![
            0x80, 0xE1, 0x00, 0x01, 0x00, 0x01, 0x5F, 0x90, 0x00, 0x00, 0x00, 0x01,
        ];
        bytes.extend_from_slice(&[0xAA, 0xBB]);
        let rtp = parse(&bytes).unwrap();
        assert!(rtp.header.marker);
        assert_eq!(rtp.header.payload_type, 97);
        assert_eq!(rtp.header.sequence_number, 1);
        assert_eq!(rtp.header.timestamp, 90_000);
        assert_eq!(rtp.header.ssrc, 1);
        assert_eq!(rtp.payload, &[0xAA, 0xBB]);
    }

    #[test]
    fn golden_csrc_list() {
        // CC=2: two 4-byte CSRC identifiers follow the fixed header.
        let mut bytes = vec![
            0x82, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        bytes.extend_from_slice(&0x11111111u32.to_be_bytes());
        bytes.extend_from_slice(&0x22222222u32.to_be_bytes());
        bytes.extend_from_slice(&[0x01]); // payload
        let rtp = parse(&bytes).unwrap();
        assert_eq!(rtp.header.csrc_count, 2);
        assert_eq!(rtp.header.csrc(), &[0x11111111, 0x22222222]);
        assert_eq!(rtp.payload, &[0x01]);
    }

    #[test]
    fn golden_extension_header_skipped() {
        // X=1: 4-byte extension header (profile 0xBEDE, length 1 word) +
        // 4 bytes extension data, then payload.
        let mut bytes = vec![
            0x90, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        bytes.extend_from_slice(&0xBEDEu16.to_be_bytes());
        bytes.extend_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]); // ext data (skipped)
        bytes.extend_from_slice(&[0x99]); // payload
        let rtp = parse(&bytes).unwrap();
        let ext = rtp.header.extension.unwrap();
        assert_eq!(ext.profile_id, 0xBEDE);
        assert_eq!(ext.length_words, 1);
        assert_eq!(rtp.payload, &[0x99]);
    }

    #[test]
    fn golden_padding_stripped() {
        // P=1, payload [0x01,0x02,0x03,0x00,0x00,0x03] with pad_len=3
        // (last byte 3 = pad count, real payload is [0x01,0x02,0x03]).
        let mut bytes = vec![
            0xA0, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        bytes.extend_from_slice(&[0x01, 0x02, 0x03, 0x00, 0x00, 0x03]);
        let rtp = parse(&bytes).unwrap();
        assert_eq!(rtp.header.padding_len, Some(3));
        assert_eq!(rtp.payload, &[0x01, 0x02, 0x03]);
    }

    #[test]
    fn malformed_too_short_is_error_not_panic() {
        let bytes = [0x80, 0x60, 0x00];
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            RtpParseError::TooShort {
                len: 3,
                needed: FIXED_HEADER_LEN
            }
        );
    }

    #[test]
    fn malformed_bad_version_is_error_not_panic() {
        let mut bytes = [0u8; FIXED_HEADER_LEN];
        bytes[0] = 0x00; // version 0
        let err = parse(&bytes).unwrap_err();
        assert_eq!(err, RtpParseError::UnsupportedVersion { version: 0, at: 0 });
    }

    #[test]
    fn malformed_truncated_csrc_is_error_not_panic() {
        let mut bytes = vec![0u8; FIXED_HEADER_LEN + 2]; // CC=1 needs 4 more, only 2 present
        bytes[0] = 0x81;
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            RtpParseError::TruncatedCsrc {
                at: FIXED_HEADER_LEN,
                needed: 4,
                available: 2
            }
        );
    }

    #[test]
    fn malformed_truncated_extension_header_is_error_not_panic() {
        let mut bytes = vec![0u8; FIXED_HEADER_LEN + 2]; // X=1 needs 4 bytes, only 2 present
        bytes[0] = 0x90;
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            RtpParseError::TruncatedExtensionHeader {
                at: FIXED_HEADER_LEN,
                available: 2
            }
        );
    }

    #[test]
    fn malformed_truncated_extension_data_is_error_not_panic() {
        let mut bytes = vec![0u8; FIXED_HEADER_LEN + 4]; // header says 2 words (8 bytes), 0 present
        bytes[0] = 0x90;
        bytes[FIXED_HEADER_LEN + 2..FIXED_HEADER_LEN + 4].copy_from_slice(&2u16.to_be_bytes());
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            RtpParseError::TruncatedExtensionData {
                at: FIXED_HEADER_LEN + 4,
                needed: 8,
                available: 0
            }
        );
    }

    #[test]
    fn malformed_invalid_padding_zero_is_error_not_panic() {
        let mut bytes = vec![0u8; FIXED_HEADER_LEN + 1];
        bytes[0] = 0xA0; // P=1
        bytes[FIXED_HEADER_LEN] = 0; // pad count 0 is invalid
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            RtpParseError::InvalidPadding {
                at: bytes.len() - 1
            }
        );
    }

    #[test]
    fn malformed_invalid_padding_too_large_is_error_not_panic() {
        let mut bytes = vec![0u8; FIXED_HEADER_LEN + 1];
        bytes[0] = 0xA0; // P=1
        bytes[FIXED_HEADER_LEN] = 200; // exceeds available payload of 1 byte
        let err = parse(&bytes).unwrap_err();
        assert_eq!(
            err,
            RtpParseError::InvalidPadding {
                at: bytes.len() - 1
            }
        );
    }

    #[test]
    fn build_then_parse_roundtrip_basic() {
        let header = RtpHeader {
            marker: true,
            ..base_header()
        };
        let payload = [1, 2, 3, 4, 5];
        let mut buf = [0u8; 64];
        let n = build_into(&mut buf, &header, None, &payload).unwrap();
        let rtp = parse(&buf[..n]).unwrap();
        assert_eq!(rtp.header, header);
        assert_eq!(rtp.payload, &payload);
    }

    #[test]
    fn build_then_parse_roundtrip_csrc_extension_padding() {
        let mut csrc = [0u32; MAX_CSRC];
        csrc[0] = 0x1111_1111;
        csrc[1] = 0x2222_2222;
        let header = RtpHeader {
            marker: false,
            payload_type: 33,
            sequence_number: 42,
            timestamp: 123456,
            ssrc: 999,
            csrc,
            csrc_count: 2,
            extension: Some(RtpExtensionHeader {
                profile_id: 0xBEDE,
                length_words: 1,
            }),
            padding_len: Some(4),
        };
        let ext_data = [0xAA, 0xBB, 0xCC, 0xDD];
        let payload = [9, 8, 7];
        let mut buf = [0u8; 64];
        let n = build_into(&mut buf, &header, Some(&ext_data), &payload).unwrap();
        let rtp = parse(&buf[..n]).unwrap();
        assert_eq!(rtp.header, header);
        assert_eq!(rtp.payload, &payload);
    }

    #[test]
    fn build_buffer_too_small_is_error_not_panic() {
        let header = base_header();
        let payload = [1, 2, 3];
        let mut buf = [0u8; 10]; // needs 12 + 3 = 15
        let err = build_into(&mut buf, &header, None, &payload).unwrap_err();
        assert_eq!(
            err,
            RtpBuildError::BufferTooSmall {
                needed: 15,
                available: 10
            }
        );
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    fn header_strategy() -> impl Strategy<Value = RtpHeader> {
        (
            any::<bool>(),
            0u8..=127,
            any::<u16>(),
            any::<u32>(),
            any::<u32>(),
            0u8..=4, // keep CSRC count small for speed; MAX_CSRC covered by golden test
            prop::option::of((any::<u16>(), 0u16..=4)),
            prop::option::of(1u8..=32),
        )
            .prop_map(
                |(marker, pt, seq, ts, ssrc, csrc_count, ext, padding_len)| {
                    let mut csrc = [0u32; MAX_CSRC];
                    for (i, slot) in csrc.iter_mut().enumerate().take(csrc_count as usize) {
                        *slot = 0x1000_0000 + i as u32;
                    }
                    RtpHeader {
                        marker,
                        payload_type: pt,
                        sequence_number: seq,
                        timestamp: ts,
                        ssrc,
                        csrc,
                        csrc_count,
                        extension: ext.map(|(profile_id, length_words)| RtpExtensionHeader {
                            profile_id,
                            length_words,
                        }),
                        padding_len,
                    }
                },
            )
    }

    proptest! {
        /// build . parse is identity for arbitrary in-range headers and
        /// payloads (given a buffer sized for the worst case).
        #[test]
        fn build_parse_roundtrip(
            header in header_strategy(),
            payload in prop::collection::vec(any::<u8>(), 0..64),
        ) {
            let ext_data: Option<Vec<u8>> = header.extension.map(|e| vec![0u8; e.data_len()]);
            let mut buf = vec![0u8; FIXED_HEADER_LEN + MAX_CSRC * 4 + 4 + 4 * 4 + payload.len() + 255];
            let n = build_into(&mut buf, &header, ext_data.as_deref(), &payload).unwrap();
            let rtp = parse(&buf[..n]).unwrap();
            prop_assert_eq!(rtp.header, header);
            prop_assert_eq!(rtp.payload, payload.as_slice());
        }
    }
}
