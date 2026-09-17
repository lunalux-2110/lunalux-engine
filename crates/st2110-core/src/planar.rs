//! Packed ST 2110-20 pgroups ↔ planar full-range 16-bit samples.
//!
//! **Ruling 8 (`codec-plugin.md`): RFC 4175 pgroups never cross the codec
//! boundary.** Pixel packing is ST 2110-20's wire framing and therefore
//! this engine's domain (ADR 0015 §1, ADR 0026 §1) — no codec author
//! implements RFC 4175, and a codec that was handed packed bytes would
//! either refuse them or, worse, read them as samples. This module is
//! where the engine holds up its end of that.
//!
//! It lives beside [`crate::pgroup`] because that is what its callers
//! force: `lunalux-stream`'s coded sender unpacks on the way in and its
//! coded receiver packs on the way out, and both already depend on this
//! crate for the pgroup code itself. Nothing above `st2110-core` should
//! have to know how a pixel group is laid out.
//!
//! # The two formats
//!
//! **Packed** is RFC 4175 §4.3, which [`crate::pgroup`] documents: two
//! horizontally adjacent pixels sharing one chroma pair in five octets,
//! `cb y0 cr y1` concatenated MSB-first, 10 bits each. Rows are
//! `width / 2 * 5` bytes. This is what a -20 receiver puts in a frame
//! buffer and what a -20 sender takes out of one.
//!
//! **Planar** is three separate planes of `u16` samples in native byte
//! order. In **4:2:2** — what the pgroup converters below deal in — Y is
//! full width, Cb and Cr are half width, and all three are full height
//! (4:2:2 keeps every line). In **4:4:4** all three planes are full width
//! as well. Each plane has its own stride in *bytes*, because that is what
//! the codec ABI's `strides[]` carries and what a platform surface
//! reports.
//!
//! # The two conversions, and which brief needs which
//!
//! **Packed ↔ planar 4:2:2** ([`unpack_to_planar`], [`pack_from_planar`])
//! is ruling 8's: pgroups never cross the codec boundary, so the host
//! converts. That is C-05's pair.
//!
//! **Chroma 4:2:2 ↔ 4:4:4** ([`up_chroma_422_to_444`],
//! [`down_chroma_444_to_422`]) is MV-06's. No producer of a 4:4:4 frame
//! needs the up direction — a GPU compositor writes its planes directly
//! (MV-02) — but a composed 4:4:4 wall re-sent as ordinary ST 2110-20
//! needs the down direction, and a down-sample is only meaningful beside
//! the up-sample it inverts. ST 2110-20's 4:2:2 is left-sited, so the
//! inverse is exactly "take the even columns back" (C-01, ADR 0026
//! decision 4), and `down(up(x)) == x` is proved here by enumeration
//! rather than asserted.
//!
//! # Full-range 16 bits, and why the shift is not a scale
//!
//! Ruling 3: a 10-bit sample crosses the codec boundary normalized over
//! the **full** 16-bit range, `c << 6 | c >> 4` out and `>> 6` back. That
//! is bit replication, and it matters that it is replication rather than
//! arithmetic: the top 10 bits are the code and the bottom 6 are the
//! code's own high bits repeated, so `1023` maps to `65535` exactly and
//! not to `65472`. An `R16Unorm` texture normalizes over the full range,
//! so this is the layout that costs a GPU codec nothing; a host that sent
//! right-justified codes instead would produce a picture at 1/64
//! amplitude, which is loud rather than subtle — that being the point.
//!
//! The inverse is exact for every one of the 1024 codes, which
//! [`tests::the_full_range_round_trip_is_exact_for_every_code`] checks by
//! enumeration rather than by sampling.

use crate::pgroup::{self, PixelGroup, MAX_COMPONENT, PGROUP_BYTES, PGROUP_PIXELS};
use thiserror::Error;

/// Bytes in one planar sample. Ruling 3: 10-bit samples cross as 16 bits.
pub const PLANAR_BYTES_PER_SAMPLE: usize = 2;

/// What can be wrong with a conversion's geometry.
///
/// Every variant carries the numbers, because "planar conversion failed"
/// tells whoever reads the log nothing they can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PlanarError {
    #[error("width {width} must be even and non-zero for 4:2:2")]
    InvalidWidth { width: u32 },
    #[error("height {height} must be non-zero")]
    InvalidHeight { height: u32 },
    #[error("packed buffer holds {actual} bytes, and {width}x{height} of pgroups is {expected}")]
    PackedLength {
        width: u32,
        height: u32,
        expected: usize,
        actual: usize,
    },
    #[error(
        "the {plane} plane's stride is {stride} bytes, and a row of {samples} 16-bit samples \
         needs at least {needed}"
    )]
    PlaneStride {
        plane: &'static str,
        stride: usize,
        samples: usize,
        needed: usize,
    },
    #[error(
        "the {plane} plane holds {actual} bytes, and {rows} rows of {stride} bytes needs \
         {needed}"
    )]
    PlaneLength {
        plane: &'static str,
        rows: u32,
        stride: usize,
        needed: usize,
        actual: usize,
    },
}

/// How the three planes of a planar frame are sized relative to each
/// other.
///
/// Named rather than assumed, which is ruling 1's lesson applied one layer
/// down: every bug this conversion can have is two pieces of code
/// disagreeing about how wide a chroma plane is, and a geometry that
/// carries the answer is a geometry they cannot disagree about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanarChroma {
    /// Chroma at half width, full height — the ST 2110-20 wire format's
    /// own structure, and the only one the pgroup converters below speak.
    Yuv422,
    /// Every plane full size. No conversion produces this; a producer that
    /// has 4:4:4 pixels already writes them (MV-02's compositor), and ADR
    /// 0026 decision 4 is why the codec is configured for it.
    Yuv444,
}

/// The plane geometry a planar frame of this raster has.
///
/// One place that answers "how big are the three planes", so an allocator,
/// a converter and the frame handed to a codec cannot disagree — a
/// disagreement there is read past the end of a plane, which is the worst
/// failure this conversion can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanarGeometry {
    pub width: u32,
    pub height: u32,
    pub chroma: PlanarChroma,
}

impl PlanarGeometry {
    /// Validate a raster and describe its planes.
    ///
    /// `chroma` is spelled at every call site on purpose. The alternative
    /// — a default of 4:2:2 because that is what the engine had first —
    /// is exactly the assumption `codec-plugin.md` ruling 1 exists to
    /// forbid, one layer further down.
    pub fn new(width: u32, height: u32, chroma: PlanarChroma) -> Result<Self, PlanarError> {
        if width == 0 || !width.is_multiple_of(2) {
            return Err(PlanarError::InvalidWidth { width });
        }
        if height == 0 {
            return Err(PlanarError::InvalidHeight { height });
        }
        Ok(Self {
            width,
            height,
            chroma,
        })
    }

    /// Samples per row, per plane: Y at full width, chroma at half in
    /// 4:2:2 and at full width in 4:4:4.
    pub fn plane_samples(&self) -> [usize; 3] {
        let chroma = match self.chroma {
            PlanarChroma::Yuv422 => (self.width / 2) as usize,
            PlanarChroma::Yuv444 => self.width as usize,
        };
        [self.width as usize, chroma, chroma]
    }

    /// Bytes in one row of each plane, with no padding.
    ///
    /// A caller is free to use a larger stride — a surface may report one —
    /// and the converters honour whatever stride they are given. This is
    /// the minimum.
    pub fn plane_strides(&self) -> [usize; 3] {
        self.plane_samples()
            .map(|samples| samples * PLANAR_BYTES_PER_SAMPLE)
    }

    /// Rows in each plane. Neither structure here subsamples vertically —
    /// 4:2:2 subsamples horizontally only, which is the difference from
    /// 4:2:0 and the reason the conversion to 4:4:4 is lossless where
    /// 4:2:0's is not — so all three planes are full height either way.
    pub fn plane_rows(&self) -> [u32; 3] {
        [self.height; 3]
    }

    /// Bytes in each plane at the minimum stride.
    pub fn plane_bytes(&self) -> [usize; 3] {
        let strides = self.plane_strides();
        [
            strides[0] * self.height as usize,
            strides[1] * self.height as usize,
            strides[2] * self.height as usize,
        ]
    }

    /// Bytes in all three planes together.
    pub fn total_bytes(&self) -> usize {
        self.plane_bytes().iter().sum()
    }

    /// Bytes the packed form of this raster occupies.
    ///
    /// A packed frame is RFC 4175 pgroups and therefore always 4:2:2 —
    /// this is the wire format's size, not this geometry's, and it is the
    /// same number whatever [`Self::chroma`] says. Only the pgroup
    /// converters below use it, and they refuse a geometry that is not
    /// 4:2:2 before they get here.
    pub fn packed_bytes(&self) -> usize {
        (self.width / 2) as usize * PGROUP_BYTES * self.height as usize
    }
}

/// One plane being read.
#[derive(Debug, Clone, Copy)]
pub struct PlanarPlane<'a> {
    pub data: &'a [u8],
    /// Bytes between the starts of consecutive rows.
    pub stride: usize,
}

/// One plane being written.
#[derive(Debug)]
pub struct PlanarPlaneMut<'a> {
    pub data: &'a mut [u8],
    pub stride: usize,
}

/// Names for error messages, in plane order.
const PLANE_NAMES: [&str; 3] = ["Y", "Cb", "Cr"];

/// A 10-bit code as the full-range 16-bit sample the codec boundary wants.
///
/// Bit replication: the code in the top 10 bits, its own high 6 repeated
/// underneath, so the mapping reaches both ends of the 16-bit range
/// exactly. See the module docs.
#[inline]
pub fn code_to_sample(code: u16) -> u16 {
    (code << 6) | (code >> 4)
}

/// The inverse, exact for every code [`code_to_sample`] can produce.
#[inline]
pub fn sample_to_code(sample: u16) -> u16 {
    sample >> 6
}

fn check_plane(
    index: usize,
    plane_len: usize,
    stride: usize,
    geometry: &PlanarGeometry,
) -> Result<(), PlanarError> {
    let samples = geometry.plane_samples()[index];
    let needed_stride = samples * PLANAR_BYTES_PER_SAMPLE;
    if stride < needed_stride {
        return Err(PlanarError::PlaneStride {
            plane: PLANE_NAMES[index],
            stride,
            samples,
            needed: needed_stride,
        });
    }
    let rows = geometry.plane_rows()[index];
    // The last row needs only its own samples, not a whole stride — a
    // plane sized exactly `rows * stride` is the common case, but one
    // sized to end at the last real sample is equally valid and refusing
    // it would reject a legal tightly-packed allocation.
    let needed = stride * (rows as usize - 1) + needed_stride;
    if plane_len < needed {
        return Err(PlanarError::PlaneLength {
            plane: PLANE_NAMES[index],
            rows,
            stride,
            needed,
            actual: plane_len,
        });
    }
    Ok(())
}

fn check_packed(packed_len: usize, geometry: &PlanarGeometry) -> Result<(), PlanarError> {
    let expected = geometry.packed_bytes();
    if packed_len != expected {
        return Err(PlanarError::PackedLength {
            width: geometry.width,
            height: geometry.height,
            expected,
            actual: packed_len,
        });
    }
    Ok(())
}

/// Unpack a packed 4:2:2 10-bit frame into three planes of full-range
/// 16-bit samples.
///
/// This is the pass ruling 8 puts on the host. It is one sequential read
/// of the packed frame and three sequential writes, no allocation, and no
/// per-pixel branch — the cost is honest and it is reported separately in
/// the coded sender's stats rather than folded into encode time, because
/// an operator comparing codecs should not be charged this against the
/// codec.
pub fn unpack_to_planar(
    packed: &[u8],
    width: u32,
    height: u32,
    planes: &mut [PlanarPlaneMut<'_>; 3],
) -> Result<(), PlanarError> {
    // A packed frame is pgroups, so the geometry these two converters
    // check against is 4:2:2 by definition — never the caller's choice.
    let geometry = PlanarGeometry::new(width, height, PlanarChroma::Yuv422)?;
    check_packed(packed.len(), &geometry)?;
    for (i, plane) in planes.iter().enumerate() {
        check_plane(i, plane.data.len(), plane.stride, &geometry)?;
    }

    let groups_per_row = (width / 2) as usize;
    let packed_row_bytes = groups_per_row * PGROUP_BYTES;
    let (y_stride, cb_stride, cr_stride) = (planes[0].stride, planes[1].stride, planes[2].stride);
    let [y_plane, cb_plane, cr_plane] = planes;

    for row in 0..height as usize {
        let src = &packed[row * packed_row_bytes..][..packed_row_bytes];
        let y_row = &mut y_plane.data[row * y_stride..];
        let cb_row = &mut cb_plane.data[row * cb_stride..];
        let cr_row = &mut cr_plane.data[row * cr_stride..];

        for g in 0..groups_per_row {
            let bytes: [u8; PGROUP_BYTES] = src[g * PGROUP_BYTES..][..PGROUP_BYTES]
                .try_into()
                .expect("a pgroup is PGROUP_BYTES long");
            let pg = pgroup::unpack_one(bytes);

            let y0 = code_to_sample(pg.y0).to_ne_bytes();
            let y1 = code_to_sample(pg.y1).to_ne_bytes();
            let cb = code_to_sample(pg.cb).to_ne_bytes();
            let cr = code_to_sample(pg.cr).to_ne_bytes();

            let yi = g * PGROUP_PIXELS * PLANAR_BYTES_PER_SAMPLE;
            y_row[yi..yi + 2].copy_from_slice(&y0);
            y_row[yi + 2..yi + 4].copy_from_slice(&y1);

            let ci = g * PLANAR_BYTES_PER_SAMPLE;
            cb_row[ci..ci + 2].copy_from_slice(&cb);
            cr_row[ci..ci + 2].copy_from_slice(&cr);
        }
    }
    Ok(())
}

/// Pack three planes of full-range 16-bit samples back into a packed
/// 4:2:2 10-bit frame.
///
/// The exact inverse of [`unpack_to_planar`] for any frame that came from
/// it. Samples that did not — a decoder's output, which is a real picture
/// and not a round trip — are truncated to 10 bits by the documented
/// `>> 6`, which is the whole of the conversion in that direction.
pub fn pack_from_planar(
    planes: &[PlanarPlane<'_>; 3],
    width: u32,
    height: u32,
    packed: &mut [u8],
) -> Result<(), PlanarError> {
    // A packed frame is pgroups, so the geometry these two converters
    // check against is 4:2:2 by definition — never the caller's choice.
    let geometry = PlanarGeometry::new(width, height, PlanarChroma::Yuv422)?;
    check_packed(packed.len(), &geometry)?;
    for (i, plane) in planes.iter().enumerate() {
        check_plane(i, plane.data.len(), plane.stride, &geometry)?;
    }

    let groups_per_row = (width / 2) as usize;
    let packed_row_bytes = groups_per_row * PGROUP_BYTES;

    for row in 0..height as usize {
        let dst = &mut packed[row * packed_row_bytes..][..packed_row_bytes];
        let y_row = &planes[0].data[row * planes[0].stride..];
        let cb_row = &planes[1].data[row * planes[1].stride..];
        let cr_row = &planes[2].data[row * planes[2].stride..];

        for g in 0..groups_per_row {
            let yi = g * PGROUP_PIXELS * PLANAR_BYTES_PER_SAMPLE;
            let ci = g * PLANAR_BYTES_PER_SAMPLE;

            let pg = PixelGroup {
                cb: sample_to_code(read_sample(cb_row, ci)),
                y0: sample_to_code(read_sample(y_row, yi)),
                cr: sample_to_code(read_sample(cr_row, ci)),
                y1: sample_to_code(read_sample(y_row, yi + 2)),
            };
            // Every field is a `>> 6` of a `u16`, so it is 10 bits by
            // construction and cannot be out of range. `pack_one` would
            // re-check all four per pixel group on the frame path; this
            // asserts the invariant once, in a debug build, instead.
            debug_assert!(
                pg.cb <= MAX_COMPONENT
                    && pg.y0 <= MAX_COMPONENT
                    && pg.cr <= MAX_COMPONENT
                    && pg.y1 <= MAX_COMPONENT
            );
            dst[g * PGROUP_BYTES..][..PGROUP_BYTES]
                .copy_from_slice(&pgroup::pack_one(pg).expect("a >> 6 of a u16 is always 10 bits"));
        }
    }
    Ok(())
}

/// Up-convert one 4:2:2 chroma plane to 4:4:4 **by replication**: both
/// pixels of a pixel group take the group's own sample.
///
/// This is the engine's 4:2:2 → 4:4:4 everywhere — `convert.rs` does it
/// for the display matrix, the window's unpack shader does it per pixel,
/// and `compose_wall_ycbcr444_10.wgsl` does it when it writes the wall.
/// Written here as well because MV-06 needs the conversion the *other*
/// way and a down-sample is only meaningful beside the up-sample it
/// inverts: [`down_chroma_444_to_422`] takes the even columns back, and
/// `down(up(x)) == x` is the property C-01 measured at infinite PSNR and
/// this module proves by enumeration.
///
/// Replication rather than interpolation is what makes that exact. An
/// interpolating up-sample would also survive this particular round trip
/// — the down-sample never reads the columns it invented — but it would
/// put a different picture on the wall than the window shows, and the
/// two must agree.
///
/// `width` and `height` are the **luma** raster: the source row is
/// `width / 2` samples and the destination row is `width`. Padding beyond
/// each row is left exactly as it was found, which is what
/// [`unpack_to_planar`] does with a padded surface stride and for the same
/// reason — a converter that wrote into another allocation's padding is a
/// bug that only shows on the machine whose strides are padded.
pub fn up_chroma_422_to_444(
    src: &PlanarPlane<'_>,
    dst: &mut PlanarPlaneMut<'_>,
    width: u32,
    height: u32,
) -> Result<(), PlanarError> {
    let (narrow, wide) = chroma_geometries(width, height)?;
    check_plane(CHROMA_PLANE, src.data.len(), src.stride, &narrow)?;
    check_plane(CHROMA_PLANE, dst.data.len(), dst.stride, &wide)?;

    let pairs = (width / 2) as usize;
    for row in 0..height as usize {
        let from = &src.data[row * src.stride..];
        let to = &mut dst.data[row * dst.stride..];
        // One chroma sample in, the same sample out twice. Written over
        // `chunks_exact` rather than over indices because the iterator
        // carries its own bound and the bounds checks go with it — the
        // difference C-05 measured as this converter's whole cost.
        for (group, out) in from[..pairs * PLANAR_BYTES_PER_SAMPLE]
            .chunks_exact(PLANAR_BYTES_PER_SAMPLE)
            .zip(
                to[..pairs * PGROUP_PIXELS * PLANAR_BYTES_PER_SAMPLE]
                    .chunks_exact_mut(PGROUP_PIXELS * PLANAR_BYTES_PER_SAMPLE),
            )
        {
            out[..PLANAR_BYTES_PER_SAMPLE].copy_from_slice(group);
            out[PLANAR_BYTES_PER_SAMPLE..].copy_from_slice(group);
        }
    }
    Ok(())
}

/// Down-convert one 4:4:4 chroma plane to 4:2:2 by keeping the **left-sited
/// even columns** and dropping the odd ones.
///
/// ST 2110-20's 4:2:2 is left-sited — chroma sample *n* sits on luma
/// 2*n* — so the even column *is* the pixel group's chroma, and this is
/// the exact inverse of [`up_chroma_422_to_444`]. C-01 measured the round
/// trip at infinite PSNR with the codec switched off and made it ADR
/// 0026 decision 4; MV-06 is the caller that needs the inverse direction,
/// because the multiviewer composes a 4:4:4 wall and ST 2110-20 carries
/// 4:2:2.
///
/// # What it costs, said plainly
///
/// **Nothing, for a wall composed from 4:2:2 sources at 1:1** — the odd
/// columns are copies of the even ones and dropping a copy loses nothing.
/// That is the case the multiviewer's own test asserts sample for sample.
///
/// **Half the horizontal chroma resolution, wherever the 4:4:4 plane
/// really held it**: a tile scaled into a smaller cell is resampled, so
/// neighbouring columns differ and the odd ones are gone for good. That is
/// the down-sample's floor, it is a property of the wire format rather
/// than of this code, and it is the honest price of a 2110-20 re-send of
/// a composed wall. Luma is untouched at any scale, which is why the
/// acceptance asserts luma exactly and chroma against this floor.
pub fn down_chroma_444_to_422(
    src: &PlanarPlane<'_>,
    dst: &mut PlanarPlaneMut<'_>,
    width: u32,
    height: u32,
) -> Result<(), PlanarError> {
    let (narrow, wide) = chroma_geometries(width, height)?;
    check_plane(CHROMA_PLANE, src.data.len(), src.stride, &wide)?;
    check_plane(CHROMA_PLANE, dst.data.len(), dst.stride, &narrow)?;

    let pairs = (width / 2) as usize;
    for row in 0..height as usize {
        let from = &src.data[row * src.stride..];
        let to = &mut dst.data[row * dst.stride..];
        // Two samples in, the left one out. Over `chunks_exact` for the
        // reason the up-sample is: the iterator's bound is checked once a
        // row rather than twice a sample, and at 1080p this loop runs two
        // million times a frame.
        for (pair, out) in from[..pairs * PGROUP_PIXELS * PLANAR_BYTES_PER_SAMPLE]
            .chunks_exact(PGROUP_PIXELS * PLANAR_BYTES_PER_SAMPLE)
            .zip(to[..pairs * PLANAR_BYTES_PER_SAMPLE].chunks_exact_mut(PLANAR_BYTES_PER_SAMPLE))
        {
            out.copy_from_slice(&pair[..PLANAR_BYTES_PER_SAMPLE]);
        }
    }
    Ok(())
}

/// Cb and Cr are plane 1 in [`PLANE_NAMES`]; the two converters above deal
/// in one plane at a time and say which by name in an error.
const CHROMA_PLANE: usize = 1;

/// The two geometries a chroma conversion sits between, validated once.
///
/// Both are built from the same luma raster, so a caller cannot ask for a
/// half-width plane of one height and a full-width plane of another — the
/// disagreement [`PlanarGeometry`] exists to make impossible.
fn chroma_geometries(
    width: u32,
    height: u32,
) -> Result<(PlanarGeometry, PlanarGeometry), PlanarError> {
    Ok((
        PlanarGeometry::new(width, height, PlanarChroma::Yuv422)?,
        PlanarGeometry::new(width, height, PlanarChroma::Yuv444)?,
    ))
}

#[inline]
fn read_sample(row: &[u8], offset: usize) -> u16 {
    u16::from_ne_bytes([row[offset], row[offset + 1]])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A planar frame's three planes, owned, at the minimum stride.
    struct Planes {
        data: [Vec<u8>; 3],
        strides: [usize; 3],
    }

    impl Planes {
        fn new(geometry: PlanarGeometry) -> Self {
            let strides = geometry.plane_strides();
            let bytes = geometry.plane_bytes();
            Self {
                data: [
                    vec![0u8; bytes[0]],
                    vec![0u8; bytes[1]],
                    vec![0u8; bytes[2]],
                ],
                strides,
            }
        }

        fn as_mut(&mut self) -> [PlanarPlaneMut<'_>; 3] {
            let [a, b, c] = &mut self.data;
            [
                PlanarPlaneMut {
                    data: a,
                    stride: self.strides[0],
                },
                PlanarPlaneMut {
                    data: b,
                    stride: self.strides[1],
                },
                PlanarPlaneMut {
                    data: c,
                    stride: self.strides[2],
                },
            ]
        }

        fn as_ref(&self) -> [PlanarPlane<'_>; 3] {
            [
                PlanarPlane {
                    data: &self.data[0],
                    stride: self.strides[0],
                },
                PlanarPlane {
                    data: &self.data[1],
                    stride: self.strides[1],
                },
                PlanarPlane {
                    data: &self.data[2],
                    stride: self.strides[2],
                },
            ]
        }
    }

    /// A packed frame whose every component is a stated function of its
    /// position, so a failure names the sample rather than a byte offset.
    fn packed_frame(width: u32, height: u32) -> Vec<u8> {
        let groups = (width / 2) as usize;
        let mut out = vec![0u8; groups * PGROUP_BYTES * height as usize];
        let mut row_groups = vec![PixelGroup::default(); groups];
        for y in 0..height as usize {
            for (g, pg) in row_groups.iter_mut().enumerate() {
                *pg = PixelGroup {
                    cb: ((g * 7 + y * 3) % 1024) as u16,
                    y0: ((g * 11 + y * 5) % 1024) as u16,
                    cr: ((g * 13 + y * 17) % 1024) as u16,
                    y1: ((g * 19 + y * 23) % 1024) as u16,
                };
            }
            let row = y * groups * PGROUP_BYTES;
            pgroup::pack(&row_groups, &mut out[row..row + groups * PGROUP_BYTES])
                .expect("a row packs");
        }
        out
    }

    /// One chroma plane, owned, at a stride the caller chooses — so a
    /// padded surface's stride can be exercised as easily as a tight one.
    struct ChromaPlane {
        data: Vec<u8>,
        stride: usize,
    }

    impl ChromaPlane {
        /// `samples` per row, `rows` rows, with `pad` extra bytes on the
        /// end of every row.
        fn new(samples: usize, rows: usize, pad: usize) -> Self {
            let stride = samples * PLANAR_BYTES_PER_SAMPLE + pad;
            Self {
                data: vec![0u8; stride * rows],
                stride,
            }
        }

        fn write(&mut self, row: usize, x: usize, sample: u16) {
            let at = row * self.stride + x * PLANAR_BYTES_PER_SAMPLE;
            self.data[at..at + PLANAR_BYTES_PER_SAMPLE].copy_from_slice(&sample.to_ne_bytes());
        }

        fn read(&self, row: usize, x: usize) -> u16 {
            let at = row * self.stride + x * PLANAR_BYTES_PER_SAMPLE;
            u16::from_ne_bytes([self.data[at], self.data[at + 1]])
        }

        fn as_ref(&self) -> PlanarPlane<'_> {
            PlanarPlane {
                data: &self.data,
                stride: self.stride,
            }
        }

        fn as_mut(&mut self) -> PlanarPlaneMut<'_> {
            PlanarPlaneMut {
                data: &mut self.data,
                stride: self.stride,
            }
        }
    }

    /// The property MV-06's re-send rests on, enumerated rather than
    /// sampled: **`down(up(x)) == x` for every one of the 1024 codes.**
    ///
    /// C-01 measured this as infinite PSNR with the codec switched off and
    /// ADR 0026 decision 4 made it a rule; a wall composed 4:4:4 and
    /// re-sent as ST 2110-20 4:2:2 is the caller whose correctness is that
    /// rule being true. Every code appears at both an even and an odd
    /// destination column, because the whole question is which one the
    /// down-sample takes back.
    #[test]
    fn the_chroma_round_trip_is_exact_for_every_code() {
        // 2048 samples per row, so all 1024 codes sit at even columns and
        // all 1024 at odd ones after the up-sample.
        const WIDTH: u32 = 2048;
        const HEIGHT: u32 = 2;

        let mut narrow = ChromaPlane::new((WIDTH / 2) as usize, HEIGHT as usize, 0);
        for row in 0..HEIGHT as usize {
            for x in 0..(WIDTH / 2) as usize {
                // Full-range samples, which is what crosses this boundary
                // — the codes are what they decode to.
                narrow.write(row, x, code_to_sample((x % 1024) as u16));
            }
        }

        let mut wide = ChromaPlane::new(WIDTH as usize, HEIGHT as usize, 0);
        up_chroma_422_to_444(&narrow.as_ref(), &mut wide.as_mut(), WIDTH, HEIGHT)
            .expect("the up-sample takes a valid geometry");

        // Replication, said at the samples: both pixels of a group carry
        // the group's own chroma. This is also what the compose shader
        // does, and the two must agree or the wall and the window differ.
        for row in 0..HEIGHT as usize {
            for x in 0..WIDTH as usize {
                assert_eq!(
                    wide.read(row, x),
                    narrow.read(row, x / 2),
                    "up-sampled ({row}, {x}) is not its group's chroma"
                );
            }
        }

        let mut back = ChromaPlane::new((WIDTH / 2) as usize, HEIGHT as usize, 0);
        down_chroma_444_to_422(&wide.as_ref(), &mut back.as_mut(), WIDTH, HEIGHT)
            .expect("the down-sample takes a valid geometry");
        assert_eq!(
            back.data, narrow.data,
            "down(up(x)) lost something, and this conversion is supposed to be exactly invertible"
        );

        // And every code survived, named individually rather than trusted
        // to the byte comparison above.
        for code in 0..=MAX_COMPONENT {
            let x = code as usize;
            assert_eq!(
                sample_to_code(back.read(0, x)),
                code,
                "code {code} did not survive the round trip"
            );
        }
    }

    /// The down-sample's golden vector: it keeps the **left-sited even
    /// column** and drops the odd one, which is what makes it C-01's
    /// inverse rather than an average.
    ///
    /// Also the place the conversion's floor is written down: a 4:4:4
    /// plane whose neighbouring columns differ — a resampled tile, not a
    /// replicated one — loses the odd column for good. Asserted rather
    /// than described, so nobody later "improves" this into an averaging
    /// filter and quietly breaks the exactness MV-06's acceptance rests
    /// on.
    #[test]
    fn the_down_sample_takes_the_even_column_and_the_odd_one_is_the_floor() {
        const WIDTH: u32 = 8;
        const HEIGHT: u32 = 2;

        let mut wide = ChromaPlane::new(WIDTH as usize, HEIGHT as usize, 0);
        for row in 0..HEIGHT as usize {
            for x in 0..WIDTH as usize {
                // Awkward on purpose: alternating bit patterns and the
                // ends of the range, so a shift or a byte swap is wild
                // rather than a near miss.
                let sample = match (x % 2, x) {
                    (0, 0) => 0,
                    (0, 2) => code_to_sample(MAX_COMPONENT),
                    (0, _) => code_to_sample(0x2AA),
                    (_, _) => code_to_sample(0x155),
                };
                wide.write(row, x, sample.wrapping_add(row as u16));
            }
        }

        let mut narrow = ChromaPlane::new((WIDTH / 2) as usize, HEIGHT as usize, 0);
        down_chroma_444_to_422(&wide.as_ref(), &mut narrow.as_mut(), WIDTH, HEIGHT)
            .expect("the down-sample takes a valid geometry");

        for row in 0..HEIGHT as usize {
            for x in 0..(WIDTH / 2) as usize {
                assert_eq!(
                    narrow.read(row, x),
                    wide.read(row, x * 2),
                    "({row}, {x}) is not the even column it was supposed to take"
                );
                assert_ne!(
                    narrow.read(row, x),
                    wide.read(row, x * 2 + 1),
                    "({row}, {x}) took the odd column, or averaged the pair — either way this is \
                     no longer the exact inverse of the up-sample"
                );
            }
        }
    }

    /// Padded strides are honoured and padding is left alone — the bug
    /// that only appears on a machine whose surfaces are padded, which is
    /// exactly where this converter runs (MV-06 reads an `IOSurface`).
    #[test]
    fn a_padded_stride_converts_rows_without_touching_the_padding() {
        const WIDTH: u32 = 6;
        const HEIGHT: u32 = 3;
        const PAD: usize = 8;

        let mut narrow = ChromaPlane::new((WIDTH / 2) as usize, HEIGHT as usize, PAD);
        for row in 0..HEIGHT as usize {
            for x in 0..(WIDTH / 2) as usize {
                narrow.write(row, x, code_to_sample((100 + row * 10 + x) as u16));
            }
        }

        let mut wide = ChromaPlane::new(WIDTH as usize, HEIGHT as usize, PAD);
        // A marker in every byte of the destination, so anything the
        // converter does not write can be seen to be untouched.
        wide.data.fill(0xA5);
        up_chroma_422_to_444(&narrow.as_ref(), &mut wide.as_mut(), WIDTH, HEIGHT)
            .expect("a padded plane is a legal plane");

        for row in 0..HEIGHT as usize {
            for x in 0..WIDTH as usize {
                assert_eq!(wide.read(row, x), narrow.read(row, x / 2), "({row}, {x})");
            }
            let padding = row * wide.stride + WIDTH as usize * PLANAR_BYTES_PER_SAMPLE;
            assert!(
                wide.data[padding..padding + PAD].iter().all(|&b| b == 0xA5),
                "row {row}'s padding was written into"
            );
        }

        let mut back = ChromaPlane::new((WIDTH / 2) as usize, HEIGHT as usize, PAD);
        back.data.fill(0xA5);
        down_chroma_444_to_422(&wide.as_ref(), &mut back.as_mut(), WIDTH, HEIGHT)
            .expect("a padded plane is a legal plane");
        for row in 0..HEIGHT as usize {
            for x in 0..(WIDTH / 2) as usize {
                assert_eq!(back.read(row, x), narrow.read(row, x), "({row}, {x})");
            }
            let padding = row * back.stride + (WIDTH / 2) as usize * PLANAR_BYTES_PER_SAMPLE;
            assert!(
                back.data[padding..padding + PAD].iter().all(|&b| b == 0xA5),
                "row {row}'s padding was written into"
            );
        }
    }

    /// A plane too small for the raster it claims is refused by name,
    /// rather than read or written past — the failure that would otherwise
    /// be a torn wall or a crash on the machine with the odd geometry.
    #[test]
    fn a_chroma_plane_of_the_wrong_size_is_refused_by_name() {
        const WIDTH: u32 = 64;
        const HEIGHT: u32 = 4;

        let narrow = ChromaPlane::new((WIDTH / 2) as usize, HEIGHT as usize, 0);
        // A destination sized for 4:2:2 when 4:4:4 was asked for: the
        // mistake that would write half a plane past its end.
        let mut too_small = ChromaPlane::new((WIDTH / 2) as usize, HEIGHT as usize, 0);
        let err = up_chroma_422_to_444(&narrow.as_ref(), &mut too_small.as_mut(), WIDTH, HEIGHT)
            .expect_err("a half-width destination cannot hold 4:4:4");
        assert!(
            matches!(err, PlanarError::PlaneStride { plane: "Cb", .. }),
            "the error should name the plane and its stride: {err}"
        );

        // And the raster itself is still checked: an odd width has no
        // 4:2:2 form at all.
        let mut wide = ChromaPlane::new(65, 1, 0);
        let err = down_chroma_444_to_422(&narrow.as_ref(), &mut wide.as_mut(), 65, 1)
            .expect_err("an odd width is not a 4:2:2 raster");
        assert!(
            matches!(err, PlanarError::InvalidWidth { width: 65 }),
            "{err}"
        );
    }

    #[test]
    fn the_full_range_round_trip_is_exact_for_every_code() {
        // Enumerated, not sampled: there are only 1024 of them, and "the
        // conversion is exact" is the claim ruling 3 rests on.
        for code in 0..=MAX_COMPONENT {
            assert_eq!(sample_to_code(code_to_sample(code)), code, "code {code}");
        }
        // And it reaches both ends of the 16-bit range, which is what
        // makes it a full-range normalization rather than a shift.
        assert_eq!(code_to_sample(0), 0);
        assert_eq!(code_to_sample(MAX_COMPONENT), u16::MAX);
        // A left shift alone would stop 63 short of the top, and an
        // R16Unorm texture would read white as very slightly grey.
        assert_ne!(code_to_sample(MAX_COMPONENT), MAX_COMPONENT << 6);
    }

    #[test]
    fn unpack_then_pack_returns_the_original_bytes() {
        for (width, height) in [(2, 1), (16, 4), (64, 8), (1920, 4), (1280, 3)] {
            let geometry =
                PlanarGeometry::new(width, height, PlanarChroma::Yuv422).expect("a valid raster");
            let packed = packed_frame(width, height);
            let mut planes = Planes::new(geometry);
            unpack_to_planar(&packed, width, height, &mut planes.as_mut()).expect("unpacks");

            let mut back = vec![0u8; packed.len()];
            pack_from_planar(&planes.as_ref(), width, height, &mut back).expect("packs");

            assert_eq!(back, packed, "{width}x{height} round trip");
        }
    }

    /// The golden vector, both ways, asserted sample by sample.
    ///
    /// One pixel group with four deliberately awkward codes: zero, the
    /// maximum, and two that straddle byte boundaries in the packed form
    /// (`0x2AA` and `0x155` are alternating bit patterns, so a shift off
    /// by one shows as a wildly wrong value rather than a near miss).
    #[test]
    fn the_golden_pgroup_converts_to_the_golden_samples_and_back() {
        let pg = PixelGroup {
            cb: 0,
            y0: MAX_COMPONENT,
            cr: 0x2AA,
            y1: 0x155,
        };
        let packed = pgroup::pack_one(pg).expect("in range").to_vec();

        let geometry = PlanarGeometry::new(2, 1, PlanarChroma::Yuv422).expect("a valid raster");
        let mut planes = Planes::new(geometry);
        unpack_to_planar(&packed, 2, 1, &mut planes.as_mut()).expect("unpacks");

        // Y: two samples, the two luma codes, full-range.
        assert_eq!(
            read_sample(&planes.data[0], 0),
            0xFFFF,
            "y0 = 1023 -> 65535"
        );
        assert_eq!(read_sample(&planes.data[0], 2), code_to_sample(0x155));
        assert_eq!(read_sample(&planes.data[0], 2), 0x5555, "0x155 replicated");
        // Chroma: one sample each, at half width.
        assert_eq!(read_sample(&planes.data[1], 0), 0x0000, "cb = 0 -> 0");
        assert_eq!(read_sample(&planes.data[2], 0), code_to_sample(0x2AA));
        assert_eq!(read_sample(&planes.data[2], 0), 0xAAAA, "0x2AA replicated");

        // And back to the exact five wire bytes.
        let mut back = vec![0u8; PGROUP_BYTES];
        pack_from_planar(&planes.as_ref(), 2, 1, &mut back).expect("packs");
        assert_eq!(back, packed, "the golden pgroup survives the round trip");
    }

    #[test]
    fn chroma_is_half_width_and_full_height_because_422_subsamples_horizontally() {
        let geometry =
            PlanarGeometry::new(1920, 1080, PlanarChroma::Yuv422).expect("a valid raster");
        assert_eq!(geometry.plane_samples(), [1920, 960, 960]);
        assert_eq!(geometry.plane_rows(), [1080, 1080, 1080]);
        assert_eq!(geometry.plane_strides(), [3840, 1920, 1920]);
        // The number C-04's SESSION-NOTES quoted against the packed form's
        // 5,184,000: a planar 4:2:2 16-bit 1080p frame is 8,294,400 bytes.
        assert_eq!(geometry.total_bytes(), 8_294_400);
        assert_eq!(geometry.packed_bytes(), 5_184_000);
    }

    #[test]
    fn a_larger_stride_than_the_minimum_is_honoured() {
        // A surface may report a padded stride, and the converters have to
        // write where the rows actually start rather than where a tightly
        // packed plane would put them.
        let (width, height) = (16u32, 4u32);
        let geometry =
            PlanarGeometry::new(width, height, PlanarChroma::Yuv422).expect("a valid raster");
        let packed = packed_frame(width, height);

        let strides = geometry.plane_strides().map(|s| s + 64);
        let mut data: [Vec<u8>; 3] = [
            vec![0xAA; strides[0] * height as usize],
            vec![0xAA; strides[1] * height as usize],
            vec![0xAA; strides[2] * height as usize],
        ];
        {
            let [a, b, c] = &mut data;
            let mut planes = [
                PlanarPlaneMut {
                    data: a,
                    stride: strides[0],
                },
                PlanarPlaneMut {
                    data: b,
                    stride: strides[1],
                },
                PlanarPlaneMut {
                    data: c,
                    stride: strides[2],
                },
            ];
            unpack_to_planar(&packed, width, height, &mut planes).expect("unpacks");
        }

        let planes = [
            PlanarPlane {
                data: &data[0],
                stride: strides[0],
            },
            PlanarPlane {
                data: &data[1],
                stride: strides[1],
            },
            PlanarPlane {
                data: &data[2],
                stride: strides[2],
            },
        ];
        let mut back = vec![0u8; packed.len()];
        pack_from_planar(&planes, width, height, &mut back).expect("packs");
        assert_eq!(back, packed, "padded strides round trip");

        // The padding is untouched: the converter wrote rows, not a blob.
        let row_bytes = geometry.plane_strides()[0];
        assert_eq!(
            &data[0][row_bytes..strides[0]],
            &vec![0xAA; strides[0] - row_bytes][..],
            "the Y plane's row padding was not written through"
        );
    }

    #[test]
    fn four_four_four_is_three_full_size_planes() {
        // MV-02's shape. The Y plane is identical either way; what makes a
        // geometry 4:4:4 is the chroma planes, and getting that wrong is
        // a half-width write into a full-width plane — a picture with its
        // right half black, discovered on a bench rather than here.
        let wide = PlanarGeometry::new(1920, 1080, PlanarChroma::Yuv444).expect("a valid raster");
        assert_eq!(wide.plane_samples(), [1920, 1920, 1920]);
        assert_eq!(wide.plane_rows(), [1080; 3]);
        assert_eq!(wide.plane_strides(), [3840; 3]);
        assert_eq!(wide.total_bytes(), 1920 * 1080 * 2 * 3);

        let narrow = PlanarGeometry::new(1920, 1080, PlanarChroma::Yuv422).expect("a valid raster");
        assert_eq!(narrow.plane_samples(), [1920, 960, 960]);
        assert_eq!(
            narrow.plane_samples()[0],
            wide.plane_samples()[0],
            "the luma plane does not depend on chroma structure"
        );

        // The packed form is the wire's, which is 4:2:2 whatever a planar
        // geometry says — so the two agree on it and neither converter can
        // be talked into sizing a pgroup frame from a 4:4:4 raster.
        assert_eq!(wide.packed_bytes(), narrow.packed_bytes());
    }

    #[test]
    fn a_geometry_or_buffer_that_cannot_work_is_refused_by_name() {
        let geometry = PlanarGeometry::new(16, 4, PlanarChroma::Yuv422).expect("a valid raster");
        let packed = packed_frame(16, 4);
        let mut planes = Planes::new(geometry);

        assert!(matches!(
            PlanarGeometry::new(15, 4, PlanarChroma::Yuv422),
            Err(PlanarError::InvalidWidth { width: 15 })
        ));
        assert!(matches!(
            PlanarGeometry::new(16, 0, PlanarChroma::Yuv422),
            Err(PlanarError::InvalidHeight { height: 0 })
        ));

        // A packed buffer of the wrong size names both numbers.
        let err = unpack_to_planar(&packed[..packed.len() - 1], 16, 4, &mut planes.as_mut())
            .expect_err("a short packed frame is refused");
        assert!(matches!(err, PlanarError::PackedLength { .. }), "{err}");
        assert!(err.to_string().contains("16x4"), "{err}");

        // A stride too small for its row names the plane.
        let mut short = Planes::new(geometry);
        short.strides[1] = 4;
        let err = unpack_to_planar(&packed, 16, 4, &mut short.as_mut())
            .expect_err("a short chroma stride is refused");
        assert!(
            err.to_string().contains("Cb"),
            "it names which plane: {err}"
        );
    }

    #[test]
    fn every_sample_of_a_frame_survives_both_directions() {
        // Not just the bytes: the *codes*, read back through the pgroup
        // decoder, so a conversion that happened to be self-consistent but
        // wrong would still fail.
        let (width, height) = (64u32, 6u32);
        let geometry =
            PlanarGeometry::new(width, height, PlanarChroma::Yuv422).expect("a valid raster");
        let packed = packed_frame(width, height);
        let mut planes = Planes::new(geometry);
        unpack_to_planar(&packed, width, height, &mut planes.as_mut()).expect("unpacks");

        let groups = (width / 2) as usize;
        let mut row = vec![PixelGroup::default(); groups];
        for y in 0..height as usize {
            let start = y * groups * PGROUP_BYTES;
            pgroup::unpack(&packed[start..start + groups * PGROUP_BYTES], &mut row)
                .expect("a row unpacks");
            for (g, pg) in row.iter().enumerate() {
                let yi = y * planes.strides[0] + g * 4 * PLANAR_BYTES_PER_SAMPLE / 2;
                let ci = y * planes.strides[1] + g * PLANAR_BYTES_PER_SAMPLE;
                assert_eq!(
                    sample_to_code(read_sample(&planes.data[0], yi)),
                    pg.y0,
                    "row {y} group {g} y0"
                );
                assert_eq!(
                    sample_to_code(read_sample(&planes.data[0], yi + 2)),
                    pg.y1,
                    "row {y} group {g} y1"
                );
                assert_eq!(
                    sample_to_code(read_sample(&planes.data[1], ci)),
                    pg.cb,
                    "row {y} group {g} cb"
                );
                assert_eq!(
                    sample_to_code(read_sample(&planes.data[2], ci)),
                    pg.cr,
                    "row {y} group {g} cr"
                );
            }
        }
    }
}
