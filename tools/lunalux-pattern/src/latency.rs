//! `pattern latency`: a picture whose offset you can read (LAT-01).
//!
//! Two tiles showing the same source a few frames apart look identical
//! in every pattern this tool had before this one — bars do not move, and
//! a scrolling grid repeats every few frames, so "how far behind" has no
//! answer on the screen. This pattern exists to give it one, twice over:
//!
//! - **A large frame counter**, five digits, a third of the picture tall,
//!   with an `MM:SS:FF` readout under it for context. Read both tiles, and
//!   subtract.
//! - **A thick vertical bar that advances exactly one step per frame** along
//!   a numbered ruler and wraps. Count the steps between the two bars.
//!
//! The two readings are independent ways to the same number, which is
//! the point: if the counter difference and the step count disagree, one
//! of the tiles was caught mid-update and the reading is thrown away
//! rather than believed.
//!
//! Under the ruler there is a thin **bit-strip**: the counter again, as 24
//! black-or-white cells a machine can read without OCR. The eye is the
//! acceptance; the strip is what lets a test, or a snapshot of the wall,
//! say which frame a picture is.
//!
//! # A pure function of stream position
//!
//! Everything drawn is computed from `tick` — the frame's index on the
//! sender's grid — and nothing else: no wall clock, no state carried from
//! the previous frame. That is the `sync-test`/`ident` discipline, and it
//! is what makes two streams of the same frames comparable at all: frame
//! `tick` is the same picture whichever sender carries it.
//!
//! # Built for a quarter-size tile
//!
//! The pattern is read in a multiviewer tile and on a confidence monitor
//! across a room, so everything is big: the numerals are about a third of
//! the frame height, the bar is most of a ruler step wide, and nothing
//! relies on colour — a compressed path that softens chroma still shows
//! every mark. The overlay plate, if on, sits in the top-left corner above
//! the numerals and never over them.
//!
//! **The bottom tenth of the frame is left black**, because that is where
//! a multiviewer writes a tile's name — ours included, bottom-left. A strip
//! or a ruler number under the label would be unreadable in exactly the
//! place the pattern is meant to be read.

use std::ops::Range;

use st2110_core::convert::{CHROMA_ZERO, LUMA_BLACK, LUMA_WHITE};
use st2110_core::font::{glyph, GLYPH_COLS, GLYPH_ROWS};
use st2110_core::pgroup::PixelGroup;

/// Digits in the large counter. 100 000 frames is 27 minutes at 60 fps;
/// it wraps after that, identically on both streams, so a difference read
/// across the wrap is still right in its last digits.
pub const COUNTER_DIGITS: u32 = 5;

/// Ruler steps before the bar wraps, when nobody says otherwise. At 60 fps
/// the bar sweeps twice a second; any path latency under half a second is
/// a count on the ruler, and anything longer is still on the counter.
pub const DEFAULT_STEPS: u32 = 30;
/// Fewer than this is not a ruler.
pub const MIN_STEPS: u32 = 4;
/// More than this and a step is too narrow to count on a quarter tile.
pub const MAX_STEPS: u32 = 120;

/// Every this-many steps the ruler line is drawn heavier and numbered.
const MAJOR_EVERY: u32 = 5;

/// Bits of the counter the strip carries: 16.7 million frames, 77 hours
/// at 60 fps. Far past the five displayed digits, so a reader of the strip
/// never sees it wrap in a run anybody would make.
pub const STRIP_BITS: u32 = 24;
/// One white cell at each end of the strip, so a reader can find its
/// edges and check the luma it is thresholding against.
const STRIP_GUARDS: u32 = 1;
/// Cells across the strip: the guards and the bits.
pub const STRIP_CELLS: u32 = STRIP_BITS + 2 * STRIP_GUARDS;

/// The strip ends this far down the frame, in percent: everything below
/// it is left clear for a multiviewer's tile label.
pub const STRIP_BOTTOM_PERCENT: u32 = 90;

/// The smallest raster this pattern will draw itself into. Below it the
/// numerals are a few pixels tall and nobody can read the offset, which
/// is the only thing it is for — so it is refused by name, the way
/// `sync-test` refuses.
pub const MIN_WIDTH: u32 = 128;
pub const MIN_HEIGHT: u32 = 72;

/// One column of gap after each character.
const CHAR_PITCH: u32 = GLYPH_COLS + 1;

/// The ruler's field: a dark grey, so the black gaps between steps and
/// the white bar both stand off it.
const TRACK_LUMA: u16 = 160;
/// A minor step line: visible, never mistaken for the bar.
const MINOR_LUMA: u16 = 380;
/// A major step line: brighter and twice as thick.
const MAJOR_LUMA: u16 = 620;

/// A text block: where it sits and how big its cells are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextBox {
    x0: u32,
    y0: u32,
    /// Pixels per glyph cell.
    scale: u32,
    chars: u32,
}

impl TextBox {
    fn width(&self) -> u32 {
        (self.chars * CHAR_PITCH - 1) * self.scale
    }

    fn height(&self) -> u32 {
        GLYPH_ROWS * self.scale
    }

    fn rows(&self) -> Range<u32> {
        self.y0..self.y0 + self.height()
    }

    fn columns(&self) -> Range<u32> {
        self.x0..self.x0 + self.width()
    }

    /// Whether pixel `(x, row)` is lit when this box shows `text`.
    fn lit(&self, text: &[char], x: u32, row: u32) -> bool {
        if !self.rows().contains(&row) || !self.columns().contains(&x) {
            return false;
        }
        let cell = CHAR_PITCH * self.scale;
        let into = x - self.x0;
        let place = (into / cell) as usize;
        let col = (into % cell) / self.scale;
        if col >= GLYPH_COLS {
            return false; // the gap after a character
        }
        let Some(&ch) = text.get(place) else {
            return false;
        };
        let glyph_row = ((row - self.y0) / self.scale) as usize;
        glyph(ch)[glyph_row] & (1 << (GLYPH_COLS - 1 - col)) != 0
    }
}

/// The latency pattern's geometry, worked out once for a raster.
///
/// `Copy` and a handful of integers: the frame path reads it and never
/// allocates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Latency {
    width: u32,
    height: u32,
    rate: u32,
    steps: u32,
    counter: TextBox,
    timecode: TextBox,
    /// The ruler: left edge, width of one step, and the rows it covers.
    track_x0: u32,
    step: u32,
    track_rows: (u32, u32),
    /// Width of a minor step line; a major one is twice this.
    line: u32,
    /// Gap between a step's edge and the bar inside it.
    bar_margin: u32,
    /// The ruler's numbers, under the major steps.
    label_y0: u32,
    label_scale: u32,
    /// The bit-strip: its rows and one cell's width.
    strip_rows: (u32, u32),
    strip_cell: u32,
}

impl Latency {
    /// Lay the pattern out on a `width` x `height` raster at `rate` frames
    /// per second, with `steps` ruler steps — or say why it cannot be read
    /// at that size.
    pub fn new(width: u32, height: u32, rate: u32, steps: u32) -> Result<Self, String> {
        if width < MIN_WIDTH || height < MIN_HEIGHT {
            return Err(format!(
                "the latency pattern needs at least {MIN_WIDTH}x{MIN_HEIGHT} to be readable; \
                 {width}x{height} would draw numerals nobody can read. Use a larger --size."
            ));
        }
        if !(MIN_STEPS..=MAX_STEPS).contains(&steps) {
            return Err(format!(
                "--steps {steps} is not a ruler: use {MIN_STEPS} to {MAX_STEPS}"
            ));
        }
        if rate == 0 {
            return Err("a frame rate of 0 has no frames to count".to_string());
        }

        // The numerals: as big as a third of the height or 90% of the
        // width allows, whichever binds first. At 1080p that is 55 px a
        // cell — 385 px tall digits, 190 px on a quarter-size tile.
        let counter_cols = COUNTER_DIGITS * CHAR_PITCH - 1;
        let counter_scale = (width * 9 / 10 / counter_cols).min(height * 36 / 100 / GLYPH_ROWS);
        let counter = TextBox {
            x0: (width - counter_cols * counter_scale) / 2,
            y0: height * 12 / 100,
            scale: counter_scale,
            chars: COUNTER_DIGITS,
        };

        // `MM:SS:FF`, a third of the counter's size, a gap under it.
        let timecode_scale = (counter_scale / 3).max(1);
        let timecode_cols = TIMECODE_CHARS * CHAR_PITCH - 1;
        let timecode = TextBox {
            x0: width.saturating_sub(timecode_cols * timecode_scale) / 2,
            y0: counter.y0 + counter.height() + 2 * timecode_scale,
            scale: timecode_scale,
            chars: TIMECODE_CHARS,
        };

        // From the bottom up, starting above the label band: the strip,
        // the ruler's numbers, the ruler.
        let strip_h = (height / 45).max(4);
        let strip_bottom = height * STRIP_BOTTOM_PERCENT / 100;
        let strip_rows = (strip_bottom - strip_h, strip_bottom);
        let label_scale = (height / 216).max(1);
        let gap = 2 * label_scale;
        let label_y0 = strip_rows.0.saturating_sub(gap + GLYPH_ROWS * label_scale);
        let track_top = timecode.y0 + timecode.height() + 3 * timecode_scale;
        let track_bottom = label_y0.saturating_sub(gap);

        // Whole steps across 94% of the width, centred.
        let step = width * 94 / 100 / steps;
        let track_x0 = (width - step * steps) / 2;
        let line = (step / 20).max(1);
        let bar_margin = (step / 8).max(line * 2);

        let unreadable = counter_scale < 2
            || timecode.width() > width
            || track_bottom <= track_top + 4
            || step < 4
            || bar_margin * 2 >= step;
        if unreadable {
            return Err(format!(
                "at {width}x{height} with --steps {steps} the latency pattern's numerals or ruler \
                 would be too small to read. Use a larger --size or fewer --steps."
            ));
        }

        Ok(Self {
            width,
            height,
            rate,
            steps,
            counter,
            timecode,
            track_x0,
            step,
            track_rows: (track_top, track_bottom),
            line,
            bar_margin,
            label_y0,
            label_scale,
            strip_rows,
            strip_cell: width / STRIP_CELLS,
        })
    }

    /// Which ruler step the bar is in on frame `tick`.
    pub fn bar_step(&self, tick: u64) -> u32 {
        (tick % u64::from(self.steps)) as u32
    }

    /// The pixel columns the bar covers on frame `tick`.
    fn bar_columns(&self, tick: u64) -> Range<u32> {
        let left = self.track_x0 + self.bar_step(tick) * self.step;
        left + self.bar_margin..left + self.step - self.bar_margin
    }

    /// Draw everything that does not move — the black field, the ruler
    /// and its numbers, the strip's guard cells — into a whole frame of
    /// pgroups. Done once, at construction; every frame starts from it.
    pub fn paint_static(&self, pgroups: &mut [PixelGroup]) {
        let per_row = (self.width / 2) as usize;
        let black = grey(LUMA_BLACK);
        pgroups.fill(black);
        for row in 0..self.height {
            let groups = &mut pgroups[row as usize * per_row..(row as usize + 1) * per_row];
            if (self.track_rows.0..self.track_rows.1).contains(&row) {
                self.paint_track_row(groups);
            }
            let label = TextBox {
                x0: 0,
                y0: self.label_y0,
                scale: self.label_scale,
                chars: 2,
            };
            if label.rows().contains(&row) {
                for major in (0..self.steps).step_by(MAJOR_EVERY as usize) {
                    self.paint_label(groups, major, row);
                }
            }
            if (self.strip_rows.0..self.strip_rows.1).contains(&row) {
                for guard in [0, STRIP_CELLS - 1] {
                    let cells = self.strip_cell_columns(guard);
                    for x in cells {
                        set_luma(groups, x, LUMA_WHITE);
                    }
                }
            }
        }
    }

    /// One row of the empty ruler: the field, and a line at every step
    /// boundary — heavier at every fifth.
    fn paint_track_row(&self, groups: &mut [PixelGroup]) {
        let right = self.track_x0 + self.step * self.steps;
        for x in self.track_x0..right {
            set_luma(groups, x, TRACK_LUMA);
        }
        for boundary in 0..=self.steps {
            let major = boundary.is_multiple_of(MAJOR_EVERY);
            let (luma, thickness) = if major {
                (MAJOR_LUMA, self.line * 2)
            } else {
                (MINOR_LUMA, self.line)
            };
            let at = self.track_x0 + boundary * self.step;
            // Centred on the boundary, clipped to the ruler.
            let from = at.saturating_sub(thickness / 2).max(self.track_x0);
            let to = (at + thickness.div_ceil(2)).min(right);
            for x in from..to {
                set_luma(groups, x, luma);
            }
        }
    }

    /// The number `step` under its step, centred.
    fn paint_label(&self, groups: &mut [PixelGroup], step: u32, row: u32) {
        let digits: [char; 3] = [
            char::from_digit(step / 100 % 10, 10).unwrap_or(' '),
            char::from_digit(step / 10 % 10, 10).unwrap_or(' '),
            char::from_digit(step % 10, 10).unwrap_or(' '),
        ];
        let shown = if step >= 100 {
            &digits[..]
        } else if step >= 10 {
            &digits[1..]
        } else {
            &digits[2..]
        };
        let mut label = TextBox {
            x0: 0,
            y0: self.label_y0,
            scale: self.label_scale,
            chars: shown.len() as u32,
        };
        let centre = self.track_x0 + step * self.step + self.step / 2;
        label.x0 = centre.saturating_sub(label.width() / 2);
        for x in label.columns().filter(|&x| x < self.width) {
            if label.lit(shown, x, row) {
                set_luma(groups, x, LUMA_WHITE);
            }
        }
    }

    fn strip_cell_columns(&self, cell: u32) -> Range<u32> {
        // Cells are laid from the left edge; whatever the division leaves
        // over sits at the right, past the last guard.
        cell * self.strip_cell..(cell + 1) * self.strip_cell
    }

    /// The pgroups of `row` this frame's moving content writes, or `None`
    /// when it writes none — this pattern's half of the "what changed"
    /// contract `crate::patterns` relies on, and the single source of
    /// truth for it: [`Self::draw_row`] writes nothing outside this.
    pub fn dirty_span(&self, row: u32, per_row: usize, tick: u64) -> Option<Range<usize>> {
        let pixels = if self.counter.rows().contains(&row) {
            self.counter.columns()
        } else if self.timecode.rows().contains(&row) {
            self.timecode.columns()
        } else if (self.track_rows.0..self.track_rows.1).contains(&row) {
            self.bar_columns(tick)
        } else if (self.strip_rows.0..self.strip_rows.1).contains(&row) {
            self.strip_cell_columns(STRIP_GUARDS).start.min(self.width)
                ..self
                    .strip_cell_columns(STRIP_GUARDS + STRIP_BITS - 1)
                    .end
                    .min(self.width)
        } else {
            return None;
        };
        let start = (pixels.start / 2) as usize;
        let end = (pixels.end.div_ceil(2) as usize).min(per_row);
        (start < end).then_some(start..end)
    }

    /// Draw frame `tick`'s moving content into one row: the counter, the
    /// timecode, the bar, the strip's bits.
    pub fn draw_row(&self, groups: &mut [PixelGroup], row: u32, tick: u64) {
        if self.counter.rows().contains(&row) {
            let text = counter_chars(tick);
            for x in self.counter.columns() {
                let on = self.counter.lit(&text, x, row);
                set_luma(groups, x, if on { LUMA_WHITE } else { LUMA_BLACK });
            }
        } else if self.timecode.rows().contains(&row) {
            let text = timecode_chars(tick, self.rate);
            for x in self.timecode.columns() {
                let on = self.timecode.lit(&text, x, row);
                set_luma(groups, x, if on { LUMA_WHITE } else { LUMA_BLACK });
            }
        } else if (self.track_rows.0..self.track_rows.1).contains(&row) {
            for x in self.bar_columns(tick) {
                set_luma(groups, x, LUMA_WHITE);
            }
        } else if (self.strip_rows.0..self.strip_rows.1).contains(&row) {
            let value = tick & ((1 << STRIP_BITS) - 1);
            for bit in 0..STRIP_BITS {
                let on = value >> (STRIP_BITS - 1 - bit) & 1 == 1;
                for x in self.strip_cell_columns(STRIP_GUARDS + bit) {
                    set_luma(groups, x, if on { LUMA_WHITE } else { LUMA_BLACK });
                }
            }
        }
    }
}

/// The counter's five digits for frame `tick`, leading zeros kept so a
/// digit never moves sideways as the number grows.
fn counter_chars(tick: u64) -> [char; COUNTER_DIGITS as usize] {
    let mut out = ['0'; COUNTER_DIGITS as usize];
    let mut rest = tick % 10u64.pow(COUNTER_DIGITS);
    for slot in out.iter_mut().rev() {
        *slot = char::from_digit((rest % 10) as u32, 10).unwrap_or('0');
        rest /= 10;
    }
    out
}

/// `MM:SS:FF`: minutes and seconds of stream time, and the frame within
/// the second. Minutes wrap at 60, as a timecode's do.
const TIMECODE_CHARS: u32 = 8;

fn timecode_chars(tick: u64, rate: u32) -> [char; TIMECODE_CHARS as usize] {
    let rate = u64::from(rate.max(1));
    let frames = tick % rate;
    let seconds = tick / rate % 60;
    let minutes = tick / rate / 60 % 60;
    let digit = |value: u64| char::from_digit((value % 10) as u32, 10).unwrap_or('0');
    // Frame numbers above 99 (a rate over 100 fps) show their last two
    // digits; nothing this project sends is that fast.
    [
        digit(minutes / 10),
        digit(minutes),
        ':',
        digit(seconds / 10),
        digit(seconds),
        ':',
        digit(frames / 10),
        digit(frames),
    ]
}

fn grey(y: u16) -> PixelGroup {
    PixelGroup {
        cb: CHROMA_ZERO,
        y0: y,
        cr: CHROMA_ZERO,
        y1: y,
    }
}

/// Set one pixel's luma, keeping chroma neutral. A column past the row's
/// end is ignored rather than indexed — the geometry never asks for one,
/// and the frame path is not where to find out it did.
fn set_luma(groups: &mut [PixelGroup], x: u32, y: u16) {
    let Some(group) = groups.get_mut((x / 2) as usize) else {
        return;
    };
    if x.is_multiple_of(2) {
        group.y0 = y;
    } else {
        group.y1 = y;
    }
    group.cb = CHROMA_ZERO;
    group.cr = CHROMA_ZERO;
}

/// Read the counter back out of the strip on a row of unpacked pgroups —
/// the machine half of the pattern, and what the tests hold the picture
/// against. `None` when the guard cells are not white, which is how a
/// reader knows it is not looking at this pattern (or not at this raster).
#[cfg(test)]
pub fn read_strip(row: &[PixelGroup], width: u32) -> Option<u64> {
    let cell = width / STRIP_CELLS;
    let luma = |x: u32| {
        let group = row.get((x / 2) as usize)?;
        Some(if x.is_multiple_of(2) {
            group.y0
        } else {
            group.y1
        })
    };
    let mid = (LUMA_BLACK + LUMA_WHITE) / 2;
    let centre = |index: u32| index * cell + cell / 2;
    for guard in [0, STRIP_CELLS - 1] {
        if luma(centre(guard))? < mid {
            return None;
        }
    }
    let mut value = 0u64;
    for bit in 0..STRIP_BITS {
        value = value << 1 | u64::from(luma(centre(STRIP_GUARDS + bit))? >= mid);
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(latency: &Latency, tick: u64) -> Vec<PixelGroup> {
        let per_row = (latency.width / 2) as usize;
        let mut pgroups = vec![PixelGroup::default(); per_row * latency.height as usize];
        latency.paint_static(&mut pgroups);
        for row in 0..latency.height {
            let at = row as usize * per_row;
            latency.draw_row(&mut pgroups[at..at + per_row], row, tick);
        }
        pgroups
    }

    fn row_of(latency: &Latency, pgroups: &[PixelGroup], row: u32) -> Vec<PixelGroup> {
        let per_row = (latency.width / 2) as usize;
        pgroups[row as usize * per_row..(row as usize + 1) * per_row].to_vec()
    }

    fn luma(row: &[PixelGroup], x: u32) -> u16 {
        let group = row[(x / 2) as usize];
        if x.is_multiple_of(2) {
            group.y0
        } else {
            group.y1
        }
    }

    /// Where the bar is on this frame, read off the pixels: the first run
    /// of white inside the ruler, from its left edge.
    fn bar_left_edge(latency: &Latency, pgroups: &[PixelGroup]) -> u32 {
        let row = row_of(latency, pgroups, latency.track_rows.0 + 2);
        (latency.track_x0..latency.width)
            .find(|&x| luma(&row, x) == LUMA_WHITE)
            .expect("a bar on the ruler")
    }

    /// The pattern's whole claim, read the way a person reads it: two
    /// frames `d` apart differ by `d` on the counter and by `d` steps on
    /// the ruler (modulo the wrap), and the bar moves exactly one step's
    /// width per frame.
    #[test]
    fn the_bar_and_the_counter_agree_on_every_offset() {
        let latency = Latency::new(1920, 1080, 60, DEFAULT_STEPS).expect("1080p is readable");
        let base = 12_340u64;
        let at_base = bar_left_edge(&latency, &frame(&latency, base));
        for offset in 0..(2 * DEFAULT_STEPS as u64 + 3) {
            let later = frame(&latency, base + offset);
            let strip_row = row_of(&latency, &later, latency.strip_rows.0 + 1);
            assert_eq!(
                read_strip(&strip_row, latency.width),
                Some(base + offset),
                "the strip reads the counter"
            );
            let steps_moved = (latency.bar_step(base + offset) + latency.steps
                - latency.bar_step(base))
                % latency.steps;
            assert_eq!(u64::from(steps_moved), offset % u64::from(latency.steps));
            let edge = bar_left_edge(&latency, &later);
            let expected = latency.track_x0
                + latency.bar_step(base + offset) * latency.step
                + latency.bar_margin;
            assert_eq!(edge, expected, "offset {offset}");
            if latency.bar_step(base + offset) > latency.bar_step(base) {
                assert_eq!(
                    edge - at_base,
                    steps_moved * latency.step,
                    "one step per frame"
                );
            }
        }
    }

    /// Big enough to read on a quarter-size tile of a 1080p wall: digits
    /// over a quarter of the frame tall, and a bar at least 32 pixels
    /// wide — 16 on the tile.
    #[test]
    fn at_1080p_it_is_legible_at_quarter_size() {
        let latency = Latency::new(1920, 1080, 60, DEFAULT_STEPS).unwrap();
        assert!(
            latency.counter.height() >= 1080 / 4,
            "{}",
            latency.counter.height()
        );
        let bar = latency.bar_columns(0);
        assert!(bar.end - bar.start >= 32, "{bar:?}");
        // Everything inside the frame and in order down it.
        assert!(latency.counter.rows().end <= latency.timecode.y0);
        assert!(latency.timecode.rows().end <= latency.track_rows.0);
        assert!(latency.track_rows.1 <= latency.label_y0);
        assert!(latency.label_y0 + GLYPH_ROWS * latency.label_scale <= latency.strip_rows.0);
        // The bottom tenth is the wall's, for the tile label.
        assert_eq!(latency.strip_rows.1, 972);
        // And the default overlay plate (top-left) ends above the digits.
        assert!(latency.counter.y0 >= 120, "{}", latency.counter.y0);
    }

    #[test]
    fn the_counter_and_timecode_read_what_the_frame_is() {
        assert_eq!(counter_chars(0), ['0'; 5]);
        assert_eq!(counter_chars(12_345), ['1', '2', '3', '4', '5']);
        // Wraps at five digits, never panics.
        assert_eq!(counter_chars(100_007), ['0', '0', '0', '0', '7']);
        let tc: String = timecode_chars(60 * 61 + 59, 60).iter().collect();
        assert_eq!(tc, "01:01:59");
        let tc: String = timecode_chars(25 * 3600 + 24, 25).iter().collect();
        assert_eq!(tc, "00:00:24", "minutes wrap at an hour");
    }

    /// Nothing the frame path writes falls outside the span it declared —
    /// the contract that lets the cached renderer repack only what moved.
    #[test]
    fn draw_writes_only_inside_the_declared_span() {
        let latency = Latency::new(640, 360, 30, 20).unwrap();
        let per_row = 320usize;
        for tick in [0u64, 1, 19, 20, 99_999, 100_000] {
            for row in 0..360 {
                let mut before = vec![grey(LUMA_BLACK); per_row];
                // A background the pattern never draws, so every write shows.
                before.fill(grey(777));
                let mut after = before.clone();
                latency.draw_row(&mut after, row, tick);
                let span = latency.dirty_span(row, per_row, tick);
                for (index, (a, b)) in before.iter().zip(&after).enumerate() {
                    if a != b {
                        let span = span
                            .clone()
                            .unwrap_or_else(|| panic!("row {row} wrote with no span"));
                        assert!(span.contains(&index), "row {row} tick {tick} at {index}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_raster_too_small_to_read_is_refused_by_name() {
        let err = Latency::new(64, 36, 60, DEFAULT_STEPS).unwrap_err();
        assert!(err.contains("64x36") && err.contains("--size"), "{err}");
        let err = Latency::new(1920, 1080, 60, 2).unwrap_err();
        assert!(err.contains("--steps 2"), "{err}");
        // The smallest raster that is allowed actually draws.
        let small = Latency::new(MIN_WIDTH, MIN_HEIGHT, 60, 8).expect("the minimum is readable");
        let _ = frame(&small, 42);
    }

    /// The strip is found by its guards, so a frame of some other pattern
    /// is `None` rather than a number.
    #[test]
    fn the_strip_is_not_read_off_a_frame_without_one() {
        let row = vec![grey(LUMA_BLACK); 960];
        assert_eq!(read_strip(&row, 1920), None);
    }
}
