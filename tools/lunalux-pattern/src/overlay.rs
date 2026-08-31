//! The identity/clock overlay: a dark plate burnt into a corner of every
//! pattern, naming what the stream is and proving it is still moving.
//!
//! M4-03 gave the gradient pattern a 3x5 digit font and a frame counter,
//! useful for spotting a reassembly bug but silent about *which* stream
//! you're looking at or whether it's still alive to the eye. This grows
//! that font to a full 5x7 alphanumeric set (the extra two columns and two
//! rows are what make `B` distinguishable from `R` at a glance — 3x5 can't)
//! and uses it for four static facts (name, host/source IP, destination,
//! format/essence) plus one line that changes every frame: an elapsed
//! `HH:MM:SS.mmm` clock, the frame number, and a small sweeping segment for
//! when the text itself is too far away to read.
//!
//! Everything that doesn't change per frame — the four static lines — is
//! formatted once, at [`Overlay::new`]. [`Overlay::draw`] never allocates:
//! the clock line's digits are computed arithmetically (see
//! [`clock_char`]), the same discipline `crate::patterns` already holds
//! itself to.

use std::ops::Range;
use std::time::Duration;

use st2110_core::convert::{LUMA_BLACK, LUMA_WHITE};
use st2110_core::pgroup::PixelGroup;

/// Glyph cell: 5 columns (bit 4 leftmost, bit 0 rightmost), 7 scanline rows.
const GLYPH_COLS: u32 = 5;
const GLYPH_ROWS: u32 = 7;
/// One column of gap between characters, one row of gap... times two,
/// between lines (a single row of gap reads as one glyph running into the
/// next when scaled up).
const CHAR_PITCH: u32 = GLYPH_COLS + 1;
const LINE_PITCH: u32 = GLYPH_ROWS + 2;
/// Name, host+IP, destination, format+essence, and the clock line.
const TEXT_LINES: u32 = 5;
const TEXT_HEIGHT: u32 = TEXT_LINES * LINE_PITCH;
const SWEEP_GAP: u32 = 2;
const SWEEP_HEIGHT: u32 = 3;
const CONTENT_HEIGHT: u32 = TEXT_HEIGHT + SWEEP_GAP + SWEEP_HEIGHT;
const PLATE_MARGIN: u32 = 2;
/// Gap between the frame edge and the plate, in logical (pre-scale) pixels.
const PLATE_OFFSET: u32 = 2;
/// The clock line's fixed layout: `HHH:MM:SS.mmm  F########`.
const CLOCK_LINE_LEN: usize = 24;
const SWEEP_SEGMENTS: u32 = 16;

/// Which corner the overlay plate anchors to. `--overlay off` is `None` at
/// the call site, not a variant here — there is nothing to draw for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayPosition {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// A run's identity block plus the running clock, ready to draw.
///
/// The four static lines are pre-split into glyph rows at construction;
/// the fifth (clock) line is computed fresh every [`draw`](Self::draw) call
/// from `tick` and `elapsed`, since that's the one piece of content a
/// sender can't know in advance.
pub struct Overlay {
    position: OverlayPosition,
    lines: [Vec<char>; 4],
    /// Widest line, in characters, including the clock line's fixed width
    /// — decides the plate's width.
    content_cols: u32,
}

impl Overlay {
    /// `lines` are the four static facts in display order: name, host+IP,
    /// destination, format+essence. Case doesn't matter — every character
    /// is upper-cased here, since the font only defines uppercase glyphs.
    pub fn new(position: OverlayPosition, lines: [String; 4]) -> Self {
        let lines: [Vec<char>; 4] = lines.map(|line| line.to_uppercase().chars().collect());
        let content_cols = lines
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .max(CLOCK_LINE_LEN) as u32;
        Overlay {
            position,
            lines,
            content_cols,
        }
    }

    /// The pixel columns of `row` this overlay writes, or `None` when it
    /// writes none — the frame is too small for the plate, or this row
    /// falls outside it.
    ///
    /// The single source of truth for the plate's geometry:
    /// [`Overlay::draw`] iterates exactly this range, and
    /// `crate::patterns` repacks exactly the pgroups it covers. Two
    /// separate answers to "which pixels change" is how a cached renderer
    /// starts leaving stale bytes on the wire.
    pub fn plate_span(&self, row: u32, width: u32, height: u32) -> Option<Range<u32>> {
        let scale = overlay_scale(width, height);
        let offset = PLATE_OFFSET * scale;
        let plate_w_px = (self.content_cols * CHAR_PITCH + 2 * PLATE_MARGIN) * scale;
        let plate_h_px = (CONTENT_HEIGHT + 2 * PLATE_MARGIN) * scale;
        if plate_w_px + offset > width || plate_h_px + offset > height {
            return None;
        }
        let (x0, y0) = self.origin(width, height, plate_w_px, plate_h_px, offset);
        if row < y0 || row >= y0 + plate_h_px {
            return None;
        }
        Some(x0..(x0 + plate_w_px).min(width))
    }

    /// Draws this overlay's plate into one row of `groups`, if `row` falls
    /// inside it — a no-op otherwise, including on a frame too small to
    /// hold the plate, so a caller never has to check geometry itself.
    pub fn draw(
        &self,
        groups: &mut [PixelGroup],
        row: u32,
        width: u32,
        height: u32,
        tick: u64,
        elapsed: Duration,
    ) {
        let Some(span) = self.plate_span(row, width, height) else {
            return;
        };
        let scale = overlay_scale(width, height);
        let offset = PLATE_OFFSET * scale;
        let plate_h_px = (CONTENT_HEIGHT + 2 * PLATE_MARGIN) * scale;
        let plate_w_px = (self.content_cols * CHAR_PITCH + 2 * PLATE_MARGIN) * scale;
        let (x0, y0) = self.origin(width, height, plate_w_px, plate_h_px, offset);
        let content_y = (row - y0) as i64 / scale as i64 - PLATE_MARGIN as i64;

        let per_row = groups.len();
        let x_last = span.end.min(per_row as u32 * 2);
        for pixel_x in span.start..x_last {
            let content_x = (pixel_x - x0) as i64 / scale as i64 - PLATE_MARGIN as i64;
            let on = self.pixel_on(content_x, content_y, tick, elapsed);
            let (y, cb, cr) = if on {
                (LUMA_WHITE, 512, 512)
            } else {
                (LUMA_BLACK, 512, 512)
            };
            let group = &mut groups[(pixel_x / 2) as usize];
            if pixel_x % 2 == 0 {
                group.y0 = y;
            } else {
                group.y1 = y;
            }
            group.cb = cb;
            group.cr = cr;
        }
    }

    fn origin(
        &self,
        width: u32,
        height: u32,
        plate_w_px: u32,
        plate_h_px: u32,
        offset: u32,
    ) -> (u32, u32) {
        match self.position {
            OverlayPosition::TopLeft => (offset, offset),
            OverlayPosition::TopRight => (width - offset - plate_w_px, offset),
            OverlayPosition::BottomLeft => (offset, height - offset - plate_h_px),
            OverlayPosition::BottomRight => {
                (width - offset - plate_w_px, height - offset - plate_h_px)
            }
        }
    }

    /// Whether the logical (pre-scale, plate-relative) content coordinate
    /// `(content_x, content_y)` is foreground (text or a lit sweep
    /// segment) rather than the dark plate background.
    fn pixel_on(&self, content_x: i64, content_y: i64, tick: u64, elapsed: Duration) -> bool {
        if content_x < 0 || content_y < 0 {
            return false;
        }
        let content_x = content_x as u32;
        let content_y = content_y as u32;

        if content_y < TEXT_HEIGHT {
            let line_index = content_y / LINE_PITCH;
            let row_in_line = content_y % LINE_PITCH;
            if row_in_line >= GLYPH_ROWS {
                return false; // inter-line gap
            }
            let char_index = (content_x / CHAR_PITCH) as usize;
            let col_in_char = content_x % CHAR_PITCH;
            if col_in_char >= GLYPH_COLS {
                return false; // inter-character gap
            }
            let ch = if line_index < 4 {
                self.lines[line_index as usize]
                    .get(char_index)
                    .copied()
                    .unwrap_or(' ')
            } else {
                clock_char(elapsed, tick, char_index)
            };
            let glyph = glyph_for(ch);
            return glyph[row_in_line as usize] & (1 << (GLYPH_COLS - 1 - col_in_char)) != 0;
        }

        let sweep_y = content_y - TEXT_HEIGHT;
        if !(SWEEP_GAP..SWEEP_GAP + SWEEP_HEIGHT).contains(&sweep_y) {
            return false;
        }
        let content_w = self.content_cols * CHAR_PITCH;
        if content_x >= content_w {
            return false;
        }
        let segment_w = (content_w / SWEEP_SEGMENTS).max(1);
        let lit = (tick % u64::from(SWEEP_SEGMENTS)) as u32;
        content_x / segment_w == lit
    }
}

/// Glyph size scaled to frame geometry, so a burn-in that's legible at
/// 640x360 doesn't vanish at 3840x2160 and doesn't eat the picture at
/// 640x360 either. Tied to the smaller dimension so a very wide, short
/// frame doesn't get an oversized plate.
fn overlay_scale(width: u32, height: u32) -> u32 {
    (width.min(height) / 240).max(1)
}

/// The character at `index` in the fixed-width clock line
/// `HHH:MM:SS.mmm  F########` — computed arithmetically from `elapsed` and
/// `tick` rather than formatted into a string, so drawing the overlay never
/// allocates.
fn clock_char(elapsed: Duration, tick: u64, index: usize) -> char {
    let total_secs = elapsed.as_secs();
    let hours = (total_secs / 3600).min(999);
    let minutes = (total_secs / 60) % 60;
    let seconds = total_secs % 60;
    let millis = u64::from(elapsed.subsec_millis());

    let digit = |value: u64, place: u32| -> char {
        char::from_digit(((value / 10u64.pow(place)) % 10) as u32, 10).unwrap_or('0')
    };

    match index {
        0 => digit(hours, 2),
        1 => digit(hours, 1),
        2 => digit(hours, 0),
        3 | 6 => ':',
        4 => digit(minutes, 1),
        5 => digit(minutes, 0),
        7 => digit(seconds, 1),
        8 => digit(seconds, 0),
        9 => '.',
        10 => digit(millis, 2),
        11 => digit(millis, 1),
        12 => digit(millis, 0),
        13 | 14 => ' ',
        15 => 'F',
        16..=23 => digit(tick, (23 - index) as u32),
        _ => ' ',
    }
}

/// A 5x7 bitmap for `ch`, or blank for anything the font doesn't cover
/// (lowercase is upper-cased before this is called; punctuation and
/// non-ASCII text a hostname or `--name` might contain just renders as a
/// gap rather than panicking).
fn glyph_for(ch: char) -> [u8; GLYPH_ROWS as usize] {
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

    #[test]
    fn unsupported_characters_render_as_blank() {
        assert_eq!(glyph_for('\u{2605}'), [0, 0, 0, 0, 0, 0, 0]); // ★
        assert_eq!(glyph_for(' '), [0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn every_supported_letter_and_digit_lights_at_least_one_pixel() {
        for ch in ('A'..='Z').chain('0'..='9') {
            assert_ne!(glyph_for(ch), [0, 0, 0, 0, 0, 0, 0], "{ch} is blank");
        }
    }

    #[test]
    fn clock_line_is_a_fixed_width_regardless_of_value() {
        let short = (0..CLOCK_LINE_LEN)
            .map(|i| clock_char(Duration::ZERO, 0, i))
            .collect::<String>();
        let long = (0..CLOCK_LINE_LEN)
            .map(|i| clock_char(Duration::from_millis(3_723_456), 87_654_321, i))
            .collect::<String>();
        assert_eq!(short.len(), CLOCK_LINE_LEN);
        assert_eq!(long.len(), CLOCK_LINE_LEN);
        assert_eq!(short, "000:00:00.000  F00000000");
        // 3_723_456 ms = 1h 2m 3s 456ms; frame 87654321 (8 digits, no
        // truncation at this width).
        assert_eq!(long, "001:02:03.456  F87654321");
    }

    fn render(pattern_row: &mut [PixelGroup], overlay: &Overlay, row: u32, tick: u64) {
        overlay.draw(pattern_row, row, 640, 360, tick, Duration::from_secs(tick));
    }

    #[test]
    fn draw_changes_pixels_within_the_plate_and_leaves_the_rest_alone() {
        let per_row = 320usize;
        let overlay = Overlay::new(
            OverlayPosition::TopLeft,
            [
                "LUNALUX-PATTERN".into(),
                "HOST 10.0.0.5".into(),
                "TO 239.1.1.1:6000".into(),
                "640X360 @ 30  YCBCR-4:2:2 10-BIT".into(),
            ],
        );
        let blank = vec![PixelGroup::default(); per_row];
        let mut any_row_lit = false;
        for row in 0..60 {
            let mut buf = blank.clone();
            render(&mut buf, &overlay, row, 0);
            if buf != blank {
                any_row_lit = true;
            }
            // The plate is in the top-left corner; it never reaches this
            // 640-wide frame's right edge.
            assert_eq!(buf[per_row - 1], PixelGroup::default());
        }
        assert!(any_row_lit, "no row in the plate's height drew anything");
    }

    #[test]
    fn draw_is_a_noop_on_a_frame_too_small_for_the_plate() {
        let overlay = Overlay::new(
            OverlayPosition::TopLeft,
            [
                "NAME".into(),
                "HOST 1.2.3.4".into(),
                "TO 5.6.7.8:9".into(),
                "16X16 @ 30  YCBCR-4:2:2 10-BIT".into(),
            ],
        );
        let mut row = vec![PixelGroup::default(); 8];
        overlay.draw(&mut row, 0, 16, 16, 0, Duration::ZERO);
        assert_eq!(row, vec![PixelGroup::default(); 8]);
    }
}
