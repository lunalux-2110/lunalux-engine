//! CPU reference color conversion: YCbCr 4:2:2 10-bit narrow-range BT.709 →
//! 8-bit interleaved RGB.
//!
//! This is the *reference* implementation — clarity over speed. It exists so
//! `lunalux-probe` can turn captured frames into pixel-correct PNGs, and so a
//! future GPU conversion path (M3) has a known-correct CPU result to check
//! against. No SIMD, no lookup tables, one `f64` conversion per component.
//!
//! ## Ranges (ITU-R BT.709, narrow/"legal" range, 10-bit)
//!
//! - Luma `Y'`: legal range `64..=940` (black=64, white=940), a span of 876
//!   codes — the 10-bit scaling (×4) of the familiar 8-bit `16..=235`.
//! - Chroma `Cb'`/`Cr'`: legal range `64..=960`, centered on `512` (neutral,
//!   zero chroma), a span of 896 codes — the 10-bit scaling of `16..=240`
//!   centered on `128`.
//! - Values outside these ranges (super-black/super-white/super-saturated,
//!   which ST 2110 sources may legally emit) are accepted on input and the
//!   resulting RGB is clamped to `0..=255`, not wrapped or rejected.
//!
//! ## Matrix
//!
//! Normalize to `y ∈ [0,1]`, `cb, cr ∈ [-0.5, 0.5]`, then apply the BT.709
//! full-range-relative matrix (ITU-R BT.709-6 §3.2, inverse form):
//!
//! ```text
//! R = y + 1.5748 * cr
//! G = y - 0.1873 * cb - 0.4681 * cr
//! B = y + 1.8556 * cb
//! ```
//!
//! Each of R, G, B is then clamped to `[0.0, 1.0]` and scaled to `0..=255`
//! with round-half-away-from-zero (`f64::round`).
//!
//! ## Chroma siting
//!
//! 4:2:2 carries one chroma sample pair per two luma samples
//! ([`crate::pgroup::PixelGroup`]: `cb, y0, cr, y1`). This reference upsamples
//! chroma by simple co-sited duplication — both `y0` and `y1` are converted
//! against the same `(cb, cr)` pair, with no horizontal interpolation. This
//! is the simplest correct choice and a fine reference target; a
//! higher-quality (interpolating) chroma upsampler can be added later
//! without changing this module's contract.

use crate::pgroup::PixelGroup;

/// Legal-range black code for the 10-bit luma channel.
pub const LUMA_BLACK: u16 = 64;
/// Legal-range white code for the 10-bit luma channel.
pub const LUMA_WHITE: u16 = 940;
/// Span (`LUMA_WHITE - LUMA_BLACK`) the luma channel is normalized against.
pub const LUMA_RANGE: f64 = (LUMA_WHITE - LUMA_BLACK) as f64;

/// Legal-range low code for the 10-bit chroma channels.
pub const CHROMA_LOW: u16 = 64;
/// Legal-range high code for the 10-bit chroma channels.
pub const CHROMA_HIGH: u16 = 960;
/// Neutral (zero-chroma) code, centered between [`CHROMA_LOW`] and
/// [`CHROMA_HIGH`].
pub const CHROMA_ZERO: u16 = 512;
/// Span (`CHROMA_HIGH - CHROMA_LOW`) the chroma channels are normalized
/// against.
pub const CHROMA_RANGE: f64 = (CHROMA_HIGH - CHROMA_LOW) as f64;

/// BT.709 inverse matrix coefficient: `Cr'` contribution to `R`.
const KR_CR: f64 = 1.5748;
/// BT.709 inverse matrix coefficient: `Cb'` contribution to `G`.
const KG_CB: f64 = -0.1873;
/// BT.709 inverse matrix coefficient: `Cr'` contribution to `G`.
const KG_CR: f64 = -0.4681;
/// BT.709 inverse matrix coefficient: `Cb'` contribution to `B`.
const KB_CB: f64 = 1.8556;

/// One interleaved 8-bit RGB pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Converts one 10-bit luma code plus a shared 10-bit chroma pair into an
/// 8-bit RGB pixel, per this module's documented BT.709 narrow-range matrix.
/// Out-of-legal-range input (super-black/white/saturated) is accepted and
/// the result clamped, never panics.
pub fn ycbcr_to_rgb8(y: u16, cb: u16, cr: u16) -> Rgb8 {
    let yf = (y as f64 - LUMA_BLACK as f64) / LUMA_RANGE;
    let cbf = (cb as f64 - CHROMA_ZERO as f64) / CHROMA_RANGE;
    let crf = (cr as f64 - CHROMA_ZERO as f64) / CHROMA_RANGE;

    let r = yf + KR_CR * crf;
    let g = yf + KG_CB * cbf + KG_CR * crf;
    let b = yf + KB_CB * cbf;

    Rgb8 {
        r: to_u8(r),
        g: to_u8(g),
        b: to_u8(b),
    }
}

fn to_u8(v: f64) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Converts one pixel group (2 horizontally adjacent pixels, one shared
/// chroma sample pair) into its 2 RGB8 pixels, `[left, right]`, via
/// co-sited chroma duplication (see module docs).
pub fn pgroup_to_rgb8(pg: PixelGroup) -> [Rgb8; 2] {
    [
        ycbcr_to_rgb8(pg.y0, pg.cb, pg.cr),
        ycbcr_to_rgb8(pg.y1, pg.cb, pg.cr),
    ]
}

/// Converts a row of pixel groups into interleaved RGB8 pixels in `out`
/// (`out.len()` must be at least `pgroups.len() * 2`), returning the number
/// of RGB8 pixels written. No heap allocation.
pub fn pgroups_to_rgb8(pgroups: &[PixelGroup], out: &mut [Rgb8]) -> usize {
    let needed = pgroups.len() * 2;
    let n = needed.min(out.len()) / 2;
    for (i, pg) in pgroups[..n].iter().enumerate() {
        let [left, right] = pgroup_to_rgb8(*pg);
        out[i * 2] = left;
        out[i * 2 + 1] = right;
    }
    n * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Golden vectors: 10-bit YCbCr codes computed by forward-encoding known
    /// RGB values through the BT.709 matrix (`Y = 0.2126R + 0.7152G +
    /// 0.0722B`, `Cb = (B-Y)/1.8556`, `Cr = (R-Y)/1.5748`), then scaling to
    /// narrow-range 10-bit legal codes and rounding — i.e. computed
    /// independently of this module's inverse-direction code, verified with
    /// a standalone script before being checked in. (name, Y, Cb, Cr, RGB)
    const GOLDEN: &[(&str, u16, u16, u16, Rgb8)] = &[
        ("black", 64, 512, 512, Rgb8 { r: 0, g: 0, b: 0 }),
        (
            "white",
            940,
            512,
            512,
            Rgb8 {
                r: 255,
                g: 255,
                b: 255,
            },
        ),
        ("red", 250, 409, 960, Rgb8 { r: 255, g: 0, b: 0 }),
        ("green", 691, 167, 105, Rgb8 { r: 0, g: 255, b: 0 }),
        ("blue", 127, 960, 471, Rgb8 { r: 0, g: 0, b: 255 }),
        (
            "yellow",
            877,
            64,
            553,
            Rgb8 {
                r: 255,
                g: 255,
                b: 0,
            },
        ),
        (
            "cyan",
            754,
            615,
            64,
            Rgb8 {
                r: 0,
                g: 255,
                b: 255,
            },
        ),
        (
            "magenta",
            313,
            857,
            919,
            Rgb8 {
                r: 255,
                g: 0,
                b: 255,
            },
        ),
    ];

    #[test]
    fn golden_bars_and_extremes() {
        for (name, y, cb, cr, expected) in GOLDEN {
            assert_eq!(ycbcr_to_rgb8(*y, *cb, *cr), *expected, "mismatch: {name}");
        }
    }

    #[test]
    fn super_white_clamps_not_panics() {
        // Above the 940 legal white code — real sources can emit this.
        let rgb = ycbcr_to_rgb8(1023, 512, 512);
        assert_eq!(
            rgb,
            Rgb8 {
                r: 255,
                g: 255,
                b: 255
            }
        );
    }

    #[test]
    fn super_black_clamps_not_panics() {
        let rgb = ycbcr_to_rgb8(0, 512, 512);
        assert_eq!(rgb, Rgb8 { r: 0, g: 0, b: 0 });
    }

    #[test]
    fn pgroup_co_sited_chroma_duplication() {
        // Both pixels in a pgroup share (cb, cr); y0 = black, y1 = white.
        let pg = PixelGroup {
            cb: 512,
            y0: 64,
            cr: 512,
            y1: 940,
        };
        let [left, right] = pgroup_to_rgb8(pg);
        assert_eq!(left, Rgb8 { r: 0, g: 0, b: 0 });
        assert_eq!(
            right,
            Rgb8 {
                r: 255,
                g: 255,
                b: 255
            }
        );
    }

    #[test]
    fn row_conversion_matches_per_pixel() {
        let pgroups = [
            PixelGroup {
                cb: 512,
                y0: 64,
                cr: 512,
                y1: 940,
            },
            PixelGroup {
                cb: 409,
                y0: 250,
                cr: 960,
                y1: 250,
            },
        ];
        let mut out = [Rgb8::default(); 4];
        let n = pgroups_to_rgb8(&pgroups, &mut out);
        assert_eq!(n, 4);
        assert_eq!(out[0], Rgb8 { r: 0, g: 0, b: 0 });
        assert_eq!(
            out[1],
            Rgb8 {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(out[2], Rgb8 { r: 255, g: 0, b: 0 });
        assert_eq!(out[3], Rgb8 { r: 255, g: 0, b: 0 });
    }
}
