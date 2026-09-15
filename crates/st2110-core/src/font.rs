//! The 5x7 bitmap font LunaLux burns into pictures.
//!
//! Two callers, one font. `lunalux-pattern`'s identity overlay (M4-03,
//! grown to a full alphanumeric set in M4-05) draws it into packed 4:2:2
//! pgroups on the CPU; the multiviewer's wall labels (MV-04) hand the same
//! rows to a compute shader that writes them into 10-bit planes on the
//! GPU. The glyphs live here so there is one answer to "what does a `B`
//! look like" rather than one per output path — a second table would
//! drift, and the drift would only ever be visible on a wall nobody is
//! looking at closely.
//!
//! This is deliberately not typography. It is UMD and burn-in: uppercase,
//! digits, and the handful of punctuation marks that appear in a hostname,
//! an address or a tile name. Anything else renders as a gap, which is the
//! right failure for text burnt into a picture — a missing glyph is a
//! space, never a panic on the frame path.

/// Glyph cell: 5 columns (bit 4 leftmost, bit 0 rightmost), 7 scanline
/// rows.
pub const GLYPH_COLS: u32 = 5;
pub const GLYPH_ROWS: u32 = 7;

/// A 5x7 bitmap for `ch`, or blank for anything the font does not cover.
///
/// Callers upper-case first: only uppercase glyphs are defined, and a
/// lowercase `b` would otherwise be a gap rather than a `B`. Punctuation
/// and non-ASCII text a hostname or a tile label might contain renders as
/// a gap rather than panicking.
pub fn glyph(ch: char) -> [u8; GLYPH_ROWS as usize] {
    match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        '3' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b00001, 0b10001, 0b01110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00001, 0b00001, 0b00001, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10001, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        ':' => [0, 0b00100, 0, 0, 0b00100, 0, 0],
        '.' => [0, 0, 0, 0, 0, 0, 0b00100],
        '-' => [0, 0, 0, 0b01110, 0, 0, 0],
        '@' => [
            0b01110, 0b10001, 0b10110, 0b10101, 0b10110, 0b10000, 0b01110,
        ],
        '/' => [0b00001, 0b00010, 0b00100, 0b00100, 0b01000, 0b10000, 0],
        '_' => [0, 0, 0, 0, 0, 0, 0b11111],
        _ => [0, 0, 0, 0, 0, 0, 0], // space, and anything the font doesn't cover.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLANK: [u8; GLYPH_ROWS as usize] = [0, 0, 0, 0, 0, 0, 0];

    #[test]
    fn unsupported_characters_render_as_blank() {
        assert_eq!(glyph('\u{2605}'), BLANK); // ★
        assert_eq!(glyph(' '), BLANK);
    }

    #[test]
    fn every_supported_letter_and_digit_lights_at_least_one_pixel() {
        for ch in ('A'..='Z').chain('0'..='9') {
            assert_ne!(glyph(ch), BLANK, "{ch} is blank");
        }
    }

    /// No glyph may set a bit outside its five columns: the drawing code
    /// on both paths tests `1 << (GLYPH_COLS - 1 - col)`, so a stray bit 5
    /// would be a pixel nothing ever draws and a cell one column wider
    /// than the pitch allows.
    #[test]
    fn no_glyph_sets_a_bit_outside_the_cell() {
        for ch in ('A'..='Z')
            .chain('0'..='9')
            .chain([':', '.', '-', '@', '/', '_'])
        {
            for (row, bits) in glyph(ch).iter().enumerate() {
                assert_eq!(
                    bits & !0b11111,
                    0,
                    "{ch} row {row} sets a bit outside {GLYPH_COLS} columns"
                );
            }
        }
    }
}
