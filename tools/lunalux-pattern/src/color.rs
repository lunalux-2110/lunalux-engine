//! RGB → narrow-range YCbCr 4:2:2 10-bit color: the encode direction
//! `st2110_core::convert` does not provide (that module only decodes, for
//! turning captured frames into PNGs). Coefficients and legal-range
//! constants are shared with that module so encode and decode agree.

use st2110_core::convert::{CHROMA_RANGE, CHROMA_ZERO, LUMA_BLACK, LUMA_RANGE};
use st2110_core::pgroup::MAX_COMPONENT;

/// BT.709 forward matrix (ITU-R BT.709-6 §3.2): `Y' = 0.2126R' + 0.7152G' +
/// 0.0722B'`, `Cb' = (B'-Y')/1.8556`, `Cr' = (R'-Y')/1.5748` — the same
/// divisors `st2110_core::convert`'s inverse matrix multiplies by.
const KY_R: f64 = 0.2126;
const KY_G: f64 = 0.7152;
const KY_B: f64 = 0.0722;
const KCB_DIV: f64 = 1.8556;
const KCR_DIV: f64 = 1.5748;

/// One normalized (`0.0..=1.0` nominal, out-of-range accepted and clamped
/// on the way out) gamma-encoded RGB triple.
#[derive(Debug, Clone, Copy)]
pub struct Rgb01 {
    pub r: f64,
    pub g: f64,
    pub b: f64,
}

/// Converts normalized RGB to narrow-range 10-bit `(Y, Cb, Cr)`, the
/// inverse of `st2110_core::convert::ycbcr_to_rgb8`'s documented matrix.
pub fn rgb01_to_ycbcr10(rgb: Rgb01) -> (u16, u16, u16) {
    let y = KY_R * rgb.r + KY_G * rgb.g + KY_B * rgb.b;
    let cb = (rgb.b - y) / KCB_DIV;
    let cr = (rgb.r - y) / KCR_DIV;
    (
        to_code(f64::from(LUMA_BLACK) + y * LUMA_RANGE),
        to_code(f64::from(CHROMA_ZERO) + cb * CHROMA_RANGE),
        to_code(f64::from(CHROMA_ZERO) + cr * CHROMA_RANGE),
    )
}

fn to_code(v: f64) -> u16 {
    v.round().clamp(0.0, f64::from(MAX_COMPONENT)) as u16
}

/// The eight SMPTE-order colour-bar names and which of R, G, B are "on" —
/// also every name [`parse_color`] accepts.
pub const BAR_ORDER: [(&str, bool, bool, bool); 8] = [
    ("white", true, true, true),
    ("yellow", true, true, false),
    ("cyan", false, true, true),
    ("green", false, true, false),
    ("magenta", true, false, true),
    ("red", true, false, false),
    ("blue", false, false, true),
    ("black", false, false, false),
];

/// 100% amplitude bars' `(Y, Cb, Cr)`, in [`BAR_ORDER`] order — the golden
/// vectors already checked into the repo
/// (`tools/lunalux-viewer-dev/src/synthetic.rs`'s `BARS`, and
/// `st2110_core::convert`'s own `GOLDEN` test table, independently
/// verified against textbook RGB), reused verbatim rather than retyped.
pub const BARS_100: [(u16, u16, u16); 8] = [
    (940, 512, 512), // white
    (877, 64, 553),  // yellow
    (754, 615, 64),  // cyan
    (691, 167, 105), // green
    (313, 857, 919), // magenta
    (250, 409, 960), // red
    (127, 960, 471), // blue
    (64, 512, 512),  // black
];

/// Bar colours at the requested amplitude. 100 reuses [`BARS_100`]
/// verbatim; any other level (75, per the classic EBU/SMPTE 75% bars) is
/// derived by scaling each bar's "on" RGB components to `level/100` and
/// re-encoding through [`rgb01_to_ycbcr10`] — the same matrix [`BARS_100`]
/// was itself computed from, so the two stay consistent.
pub fn bar_colors(level: u8) -> [(u16, u16, u16); 8] {
    if level == 100 {
        return BARS_100;
    }
    let amp = f64::from(level) / 100.0;
    let component = |on: bool| if on { amp } else { 0.0 };
    let mut out = [(0u16, 0u16, 0u16); 8];
    for (i, (_, r, g, b)) in BAR_ORDER.iter().enumerate() {
        out[i] = rgb01_to_ycbcr10(Rgb01 {
            r: component(*r),
            g: component(*g),
            b: component(*b),
        });
    }
    out
}

/// Parses a solid-color spec: one of [`BAR_ORDER`]'s names (full
/// amplitude), or a `#RRGGBB`/`RRGGBB` hex triple.
pub fn parse_color(spec: &str) -> Result<(u16, u16, u16), String> {
    if let Some((_, r, g, b)) = BAR_ORDER
        .iter()
        .find(|(name, ..)| name.eq_ignore_ascii_case(spec))
    {
        let component = |on: bool| if on { 1.0 } else { 0.0 };
        return Ok(rgb01_to_ycbcr10(Rgb01 {
            r: component(*r),
            g: component(*g),
            b: component(*b),
        }));
    }
    let hex = spec.strip_prefix('#').unwrap_or(spec);
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let names: Vec<&str> = BAR_ORDER.iter().map(|(n, ..)| *n).collect();
        return Err(format!(
            "'{spec}' is not a color name ({}) or #RRGGBB hex value",
            names.join(", ")
        ));
    }
    let byte = |s: &str| u8::from_str_radix(s, 16).expect("checked hex above");
    let r = f64::from(byte(&hex[0..2])) / 255.0;
    let g = f64::from(byte(&hex[2..4])) / 255.0;
    let b = f64::from(byte(&hex[4..6])) / 255.0;
    Ok(rgb01_to_ycbcr10(Rgb01 { r, g, b }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_amplitude_bars_match_the_checked_in_golden_vectors() {
        assert_eq!(bar_colors(100), BARS_100);
    }

    #[test]
    fn white_and_black_round_trip_through_the_forward_matrix() {
        // White and black have zero chroma either way the matrix is
        // derived, so these two are exact regardless of rounding.
        assert_eq!(
            rgb01_to_ycbcr10(Rgb01 {
                r: 1.0,
                g: 1.0,
                b: 1.0
            }),
            (940, 512, 512)
        );
        assert_eq!(
            rgb01_to_ycbcr10(Rgb01 {
                r: 0.0,
                g: 0.0,
                b: 0.0
            }),
            (64, 512, 512)
        );
    }

    #[test]
    fn seventy_five_percent_bars_sit_between_black_and_full_amplitude() {
        let bars75 = bar_colors(75);
        // Red channel only (index 5, "red"): luma above black, below the
        // 100% bar's luma.
        let (y75, ..) = bars75[5];
        let (y100, ..) = BARS_100[5];
        assert!(y75 > LUMA_BLACK && y75 < y100);
    }

    #[test]
    fn named_colors_match_the_bar_table() {
        assert_eq!(parse_color("white").unwrap(), BARS_100[0]);
        assert_eq!(parse_color("RED").unwrap(), BARS_100[5]);
    }

    #[test]
    fn hex_colors_parse_with_or_without_a_hash() {
        assert_eq!(parse_color("#ffffff").unwrap(), (940, 512, 512));
        assert_eq!(parse_color("000000").unwrap(), (64, 512, 512));
    }

    #[test]
    fn an_unrecognized_spec_is_a_clear_error_not_a_panic() {
        let err = parse_color("chartreuse").unwrap_err();
        assert!(err.contains("chartreuse"));
    }
}
