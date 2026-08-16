//! ST 2110-20 pixel group pack/unpack: YCbCr 4:2:2, 10 bits per component.
//!
//! Per RFC 4175 §4.3, this format packs two horizontally adjacent pixels
//! (sharing one chroma sample pair) into 5 octets: `Cb0 Y0 Cr0 Y1`, each
//! component 10 bits, bit-packed MSB-first with no padding.
//!
//! ```text
//! byte:    0        1        2        3        4
//! bit:   7....0   7....0   7....0   7....0   7....0
//!        |--Cb0[9:2]--| |Cb0 |---Y0[9:4]---| |Y0  |---Cr0[9:6]---|
//!                       [1:0]                [3:0]
//!        (continued)
//!        byte 3: Cr0[5:0] Y1[9:8]   byte 4: Y1[7:0]
//! ```
//!
//! i.e. the 40 bits `cb(10) y0(10) cr(10) y1(10)` are concatenated MSB-first
//! and sliced into 5 big-endian octets.

use thiserror::Error;

/// Wire size of one pixel group: 5 octets carrying 2 pixels.
pub const PGROUP_BYTES: usize = 5;

/// Pixels carried by one pixel group.
pub const PGROUP_PIXELS: usize = 2;

/// Maximum value representable by a 10-bit component.
pub const MAX_COMPONENT: u16 = 0x3FF;

/// One YCbCr 4:2:2 10-bit pixel group: two horizontally adjacent pixels
/// sharing one chroma sample pair.
///
/// Each field occupies the low 10 bits of its `u16` (values `0..=1023`);
/// the top 6 bits are always zero on values this module produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PixelGroup {
    pub cb: u16,
    pub y0: u16,
    pub cr: u16,
    pub y1: u16,
}

/// Errors from pgroup pack/unpack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PgroupError {
    /// A component value did not fit in 10 bits.
    #[error(
        "component {field} = {value} exceeds 10-bit range (max {MAX_COMPONENT}) in pgroup {index}"
    )]
    ComponentOutOfRange {
        index: usize,
        field: &'static str,
        value: u16,
    },
    /// The byte slice length was not a multiple of [`PGROUP_BYTES`].
    #[error("byte slice length {len} is not a multiple of {PGROUP_BYTES}")]
    UnalignedByteLength { len: usize },
    /// The output/input buffer was too small for the requested count of
    /// pixel groups.
    #[error("buffer holds {available} pgroups, need {needed}")]
    BufferTooSmall { needed: usize, available: usize },
}

/// Packs one pixel group into 5 wire bytes.
pub fn pack_one(pg: PixelGroup) -> Result<[u8; PGROUP_BYTES], PgroupError> {
    check_component(0, "cb", pg.cb)?;
    check_component(0, "y0", pg.y0)?;
    check_component(0, "cr", pg.cr)?;
    check_component(0, "y1", pg.y1)?;
    Ok(pack_one_unchecked(pg))
}

fn pack_one_unchecked(pg: PixelGroup) -> [u8; PGROUP_BYTES] {
    let (cb, y0, cr, y1) = (pg.cb, pg.y0, pg.cr, pg.y1);
    [
        (cb >> 2) as u8,
        (((cb & 0x3) << 6) | (y0 >> 4)) as u8,
        (((y0 & 0xF) << 4) | (cr >> 6)) as u8,
        (((cr & 0x3F) << 2) | (y1 >> 8)) as u8,
        (y1 & 0xFF) as u8,
    ]
}

/// Unpacks one pixel group from 5 wire bytes.
pub fn unpack_one(bytes: [u8; PGROUP_BYTES]) -> PixelGroup {
    let [b0, b1, b2, b3, b4] = bytes.map(u16::from);
    PixelGroup {
        cb: (b0 << 2) | (b1 >> 6),
        y0: ((b1 & 0x3F) << 4) | (b2 >> 4),
        cr: ((b2 & 0xF) << 6) | (b3 >> 2),
        y1: ((b3 & 0x3) << 8) | b4,
    }
}

fn check_component(index: usize, field: &'static str, value: u16) -> Result<(), PgroupError> {
    if value > MAX_COMPONENT {
        Err(PgroupError::ComponentOutOfRange {
            index,
            field,
            value,
        })
    } else {
        Ok(())
    }
}

/// Packs a row of pixel groups into `out`, returning the number of bytes
/// written. `out` must be at least `pgroups.len() * PGROUP_BYTES` long.
///
/// No per-call heap allocation: writes directly into the caller's buffer.
pub fn pack(pgroups: &[PixelGroup], out: &mut [u8]) -> Result<usize, PgroupError> {
    let needed = pgroups.len() * PGROUP_BYTES;
    if out.len() < needed {
        return Err(PgroupError::BufferTooSmall {
            needed: pgroups.len(),
            available: out.len() / PGROUP_BYTES,
        });
    }
    for (i, pg) in pgroups.iter().enumerate() {
        check_component(i, "cb", pg.cb)?;
        check_component(i, "y0", pg.y0)?;
        check_component(i, "cr", pg.cr)?;
        check_component(i, "y1", pg.y1)?;
        let bytes = pack_one_unchecked(*pg);
        out[i * PGROUP_BYTES..(i + 1) * PGROUP_BYTES].copy_from_slice(&bytes);
    }
    Ok(needed)
}

/// Unpacks wire bytes into a row of pixel groups in `out`, returning the
/// number of pixel groups written. `bytes.len()` must be a multiple of
/// [`PGROUP_BYTES`], and `out` must be at least `bytes.len() / PGROUP_BYTES`
/// long.
///
/// No per-call heap allocation: writes directly into the caller's buffer.
pub fn unpack(bytes: &[u8], out: &mut [PixelGroup]) -> Result<usize, PgroupError> {
    if !bytes.len().is_multiple_of(PGROUP_BYTES) {
        return Err(PgroupError::UnalignedByteLength { len: bytes.len() });
    }
    let count = bytes.len() / PGROUP_BYTES;
    if out.len() < count {
        return Err(PgroupError::BufferTooSmall {
            needed: count,
            available: out.len(),
        });
    }
    for i in 0..count {
        let chunk: [u8; PGROUP_BYTES] = bytes[i * PGROUP_BYTES..(i + 1) * PGROUP_BYTES]
            .try_into()
            .expect("chunk is exactly PGROUP_BYTES long");
        out[i] = unpack_one(chunk);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-computed byte<->pixel golden vectors. Values verified against
    /// an independent reference implementation before being checked in.
    /// (index, pgroup, wire bytes)
    const GOLDEN: &[(&str, PixelGroup, [u8; PGROUP_BYTES])] = &[
        (
            "zero",
            PixelGroup {
                cb: 0,
                y0: 0,
                cr: 0,
                y1: 0,
            },
            [0x00, 0x00, 0x00, 0x00, 0x00],
        ),
        (
            "full_scale",
            PixelGroup {
                cb: 1023,
                y0: 1023,
                cr: 1023,
                y1: 1023,
            },
            [0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
        ),
        (
            "broadcast_black",
            PixelGroup {
                cb: 512,
                y0: 64,
                cr: 512,
                y1: 64,
            },
            [0x80, 0x04, 0x08, 0x00, 0x40],
        ),
        (
            "100_percent_white_bar",
            PixelGroup {
                cb: 512,
                y0: 940,
                cr: 512,
                y1: 940,
            },
            [0x80, 0x3A, 0xC8, 0x03, 0xAC],
        ),
        (
            "asymmetric",
            PixelGroup {
                cb: 341,
                y0: 682,
                cr: 255,
                y1: 768,
            },
            [0x55, 0x6A, 0xA3, 0xFF, 0x00],
        ),
    ];

    #[test]
    fn golden_pack_one() {
        for (name, pg, bytes) in GOLDEN {
            assert_eq!(pack_one(*pg).unwrap(), *bytes, "pack mismatch: {name}");
        }
    }

    #[test]
    fn golden_unpack_one() {
        for (name, pg, bytes) in GOLDEN {
            assert_eq!(unpack_one(*bytes), *pg, "unpack mismatch: {name}");
        }
    }

    #[test]
    fn golden_row_pack_and_unpack() {
        let pgroups: Vec<PixelGroup> = GOLDEN.iter().map(|(_, pg, _)| *pg).collect();
        let expected_bytes: Vec<u8> = GOLDEN.iter().flat_map(|(_, _, b)| *b).collect();

        let mut out = vec![0u8; pgroups.len() * PGROUP_BYTES];
        let written = pack(&pgroups, &mut out).unwrap();
        assert_eq!(written, expected_bytes.len());
        assert_eq!(out, expected_bytes);

        let mut round_tripped = vec![PixelGroup::default(); pgroups.len()];
        let count = unpack(&out, &mut round_tripped).unwrap();
        assert_eq!(count, pgroups.len());
        assert_eq!(round_tripped, pgroups);
    }

    #[test]
    fn component_out_of_range_is_error_not_panic() {
        let bad = PixelGroup {
            cb: MAX_COMPONENT + 1,
            y0: 0,
            cr: 0,
            y1: 0,
        };
        let err = pack_one(bad).unwrap_err();
        assert_eq!(
            err,
            PgroupError::ComponentOutOfRange {
                index: 0,
                field: "cb",
                value: MAX_COMPONENT + 1,
            }
        );
    }

    #[test]
    fn unaligned_byte_length_is_error_not_panic() {
        let bytes = [0u8; PGROUP_BYTES + 1];
        let mut out = vec![PixelGroup::default(); 2];
        let err = unpack(&bytes, &mut out).unwrap_err();
        assert_eq!(err, PgroupError::UnalignedByteLength { len: bytes.len() });
    }

    #[test]
    fn output_buffer_too_small_is_error_not_panic() {
        let pgroups = vec![PixelGroup::default(); 3];
        let mut out = vec![0u8; PGROUP_BYTES]; // room for 1, need 3
        let err = pack(&pgroups, &mut out).unwrap_err();
        assert_eq!(
            err,
            PgroupError::BufferTooSmall {
                needed: 3,
                available: 1
            }
        );
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    fn component() -> impl Strategy<Value = u16> {
        0..=MAX_COMPONENT
    }

    fn pixel_group() -> impl Strategy<Value = PixelGroup> {
        (component(), component(), component(), component())
            .prop_map(|(cb, y0, cr, y1)| PixelGroup { cb, y0, cr, y1 })
    }

    proptest! {
        /// pack . unpack is identity for any single in-range pixel group.
        #[test]
        fn pack_unpack_one_roundtrip(pg in pixel_group()) {
            let bytes = pack_one(pg).unwrap();
            prop_assert_eq!(unpack_one(bytes), pg);
        }

        /// pack . unpack is identity for arbitrary row lengths, including 0.
        #[test]
        fn pack_unpack_row_roundtrip(pgroups in prop::collection::vec(pixel_group(), 0..64)) {
            let mut bytes = vec![0u8; pgroups.len() * PGROUP_BYTES];
            pack(&pgroups, &mut bytes).unwrap();

            let mut round_tripped = vec![PixelGroup::default(); pgroups.len()];
            unpack(&bytes, &mut round_tripped).unwrap();

            prop_assert_eq!(round_tripped, pgroups);
        }
    }
}
