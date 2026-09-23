//! The channel ident, drawn: a large numeral in the middle of the picture
//! that blinks the sounding channel's number, that many times, in step
//! with its beeps.
//!
//! # Why this exists
//!
//! AUD-01 put the channel map within reach by ear — channel *n* announces
//! itself as *n* beeps — and at the bench on 2026-09-23 the ear could not
//! collect it. The beeps were right; a person listening to them could not
//! reliably tell four from five, the video showed bars and said nothing,
//! and the converter's suspected +2 channel offset stayed a hypothesis
//! after a whole bench step spent on it.
//!
//! So the count is a picture as well as a sound. While channel 4's beeps
//! play, a `4` the height of a third of the frame blinks four times in the
//! middle of the monitor. The eye reads "4, blinked four times" in one
//! glance where the ear has to hold a count. An operator on one SDI
//! channel now measures the map instead of inferring it: the numeral names
//! the *stream* channel that is sounding, so hearing beeps on SDI 3 while
//! the screen shows `1` **is** the +2 offset, and hearing them while it
//! shows `3` means stream 1 and 2 were dropped instead — the two readings
//! the bench could not separate.
//!
//! # One clock, read twice
//!
//! Nothing here has a schedule of its own. [`Ident::slot_at`] is the slot
//! clock the samples come from, and this module asks it what to draw: the
//! numeral and the beep cannot disagree, because there is only one of
//! them. The audio position of video frame `tick` is derived from the
//! session's single epoch — both essences are functions of it (see
//! `lunalux_stream::sender`) — so picture and sound stay aligned however
//! long the run lasts. The one thing that can break that is this machine
//! missing a frame slot, which `main` already watches for and says so.
//!
//! # Drawing
//!
//! The plate's geometry never changes: it is sized for the widest channel
//! number the ident counts to, so a `9` and a `16` occupy the same box and
//! the renderer's dirty span is the same every frame (`crate::patterns`
//! repacks exactly the pgroups named by [`ChannelIdent::plate_span`]).
//! Only the pixels inside it change, and only between white and black.
//! Nothing here allocates: it is on the frame path.

use std::ops::Range;

use st2110_core::convert::{LUMA_BLACK, LUMA_WHITE};
use st2110_core::font::{glyph, GLYPH_COLS, GLYPH_ROWS};
use st2110_core::pgroup::PixelGroup;

use crate::ident::{Ident, Slot};

/// One column of gap after each character, so two digits do not touch.
const CHAR_PITCH: u32 = GLYPH_COLS + 1;
/// Black around the numeral, in logical (pre-scale) cells. It is what
/// makes the plate read as a plate — a white glyph straight onto colour
/// bars has no quiet ground to be counted against.
const PLATE_MARGIN: u32 = 1;
/// The numeral is a frame-height divided by this many glyph heights: a
/// third of the picture, which is what "readable on a confidence monitor
/// across the room" costs. Deliberately not tied to the identity
/// overlay's much smaller scale — that plate is text to read up close,
/// this is a number to count from a distance.
const FRAME_HEIGHTS_PER_GLYPH: u32 = 3;

/// The visual channel ident: an [`Ident`] plus the geometry that turns a
/// video frame number into a position in its cycle.
///
/// Built only for `--tone-ident`; every other essence draws nothing,
/// because every other essence has no channel to name.
#[derive(Debug, Clone, Copy)]
pub struct ChannelIdent {
    ident: Ident,
    /// The audio essence's sample rate and the video frame rate: the
    /// ratio that maps a frame number to a sample frame. Kept as the two
    /// numbers rather than one quotient so the mapping is exact at rates
    /// where samples-per-frame is not a whole number.
    sample_rate: u64,
    frame_rate: u64,
    /// Decimal digits in the highest channel number — the plate is sized
    /// for this, not for the numeral currently up.
    digits: u32,
}

impl ChannelIdent {
    /// `sample_rate` is the audio essence's, `frame_rate` the video's.
    pub fn new(ident: Ident, sample_rate: u32, frame_rate: u32) -> Self {
        let channels = ident.channels().max(1);
        Self {
            ident,
            sample_rate: u64::from(sample_rate),
            // A zero rate is refused by the sender config, but this is
            // built before that runs and a divide by zero on the frame
            // path is not how anyone should find out.
            frame_rate: u64::from(frame_rate).max(1),
            digits: digits(u32::from(channels)),
        }
    }

    /// What to show on video frame `tick`: the slot clock read at that
    /// frame's position in the audio, or `None` between counts.
    fn shown(&self, tick: u64) -> Option<Slot> {
        let at =
            (u128::from(tick) * u128::from(self.sample_rate) / u128::from(self.frame_rate)) as u64;
        self.ident.slot_at(at)
    }

    /// The pixel columns of `row` this overlay writes, or `None` when it
    /// writes none — the frame is too small for a legible numeral, or
    /// this row falls outside the plate.
    ///
    /// The single source of truth for the plate's geometry, the same
    /// contract [`crate::overlay::Overlay::plate_span`] holds: `draw`
    /// iterates exactly this range and `crate::patterns` repacks exactly
    /// the pgroups it covers. It does not depend on `tick`, so a frame
    /// that shows no numeral still costs the same and leaves nothing
    /// stale behind.
    pub fn plate_span(&self, row: u32, width: u32, height: u32) -> Option<Range<u32>> {
        let (x0, y0, plate_w, plate_h) = self.plate(width, height)?;
        if row < y0 || row >= y0 + plate_h {
            return None;
        }
        Some(x0..(x0 + plate_w).min(width))
    }

    /// Draws the plate into one row of `groups`, if `row` falls inside it
    /// — a no-op otherwise, including on a frame too small to hold a
    /// legible numeral, so a caller never has to check geometry itself.
    pub fn draw(&self, groups: &mut [PixelGroup], row: u32, width: u32, height: u32, tick: u64) {
        let Some(span) = self.plate_span(row, width, height) else {
            return;
        };
        let Some((x0, y0, plate_w, _)) = self.plate(width, height) else {
            return;
        };
        let scale = self.scale(width, height);
        let slot = self.shown(tick);

        // Where this frame's numeral sits: centred in the plate, so a
        // one-digit number is not hard against the left edge of a box
        // sized for two.
        let text = slot.map(|slot| {
            let shown = digits(u32::from(slot.channel));
            let text_w = shown * CHAR_PITCH * scale;
            // Centred on the *ink*, not on the cells: the last digit's
            // cell carries a trailing gap column that is not part of the
            // number, and centring on it leaves a single-digit numeral
            // visibly left of the middle of its plate.
            let ink_w = text_w - (CHAR_PITCH - GLYPH_COLS) * scale;
            let inner_w = plate_w - 2 * PLATE_MARGIN * scale;
            (x0 + PLATE_MARGIN * scale + (inner_w - ink_w) / 2, text_w)
        });
        // Which row of the glyphs this frame row is, or `None` when it is
        // the plate's own margin above or below them. Computed once, not
        // per pixel, and never as a subtraction that could run off the
        // top of the plate.
        let row_in_glyph = row
            .checked_sub(y0 + PLATE_MARGIN * scale)
            .map(|into| into / scale)
            .filter(|row_in_glyph| *row_in_glyph < GLYPH_ROWS);

        let per_row = groups.len();
        let x_last = span.end.min(per_row as u32 * 2);
        for pixel_x in span.start..x_last {
            let on = match (slot, text, row_in_glyph) {
                (Some(slot), Some((text_x, text_w)), Some(row_in_glyph))
                    if slot.lit && pixel_x >= text_x && pixel_x < text_x + text_w =>
                {
                    self.glyph_pixel(slot.channel, pixel_x - text_x, row_in_glyph, scale)
                }
                _ => false,
            };
            let y = if on { LUMA_WHITE } else { LUMA_BLACK };
            let group = &mut groups[(pixel_x / 2) as usize];
            if pixel_x % 2 == 0 {
                group.y0 = y;
            } else {
                group.y1 = y;
            }
            group.cb = 512;
            group.cr = 512;
        }
    }

    /// Whether the pixel `into` columns into the numeral, on glyph row
    /// `row_in_glyph`, is lit.
    fn glyph_pixel(&self, channel: u16, into: u32, row_in_glyph: u32, scale: u32) -> bool {
        let cell = CHAR_PITCH * scale;
        let place = into / cell;
        let col_in_char = (into % cell) / scale;
        if col_in_char >= GLYPH_COLS {
            return false; // the gap after a digit
        }
        let Some(ch) = decimal_digit(u32::from(channel), place) else {
            return false;
        };
        glyph(ch)[row_in_glyph as usize] & (1 << (GLYPH_COLS - 1 - col_in_char)) != 0
    }

    /// The plate's origin and size in pixels, or `None` when the frame
    /// cannot hold a legible one.
    fn plate(&self, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
        let scale = self.scale(width, height);
        if scale == 0 {
            return None;
        }
        let plate_w = self.plate_cols() * scale;
        let plate_h = (GLYPH_ROWS + 2 * PLATE_MARGIN) * scale;
        if plate_w > width || plate_h > height {
            return None;
        }
        // Centred: the middle of the monitor is where an operator's eye
        // already is, and a corner would compete with the identity plate.
        Some((
            (width - plate_w) / 2,
            (height - plate_h) / 2,
            plate_w,
            plate_h,
        ))
    }

    fn plate_cols(&self) -> u32 {
        self.digits * CHAR_PITCH + 2 * PLATE_MARGIN
    }

    /// Glyph size in pixels per logical cell: as tall as a third of the
    /// frame, unless the frame is too narrow to hold that numeral, in
    /// which case width decides. Zero means no legible numeral fits at
    /// all, and nothing is drawn.
    fn scale(&self, width: u32, height: u32) -> u32 {
        let by_height = height / (GLYPH_ROWS * FRAME_HEIGHTS_PER_GLYPH);
        let by_width = width / self.plate_cols();
        by_height.min(by_width)
    }
}

/// Decimal digits in `value`, at least one.
fn digits(value: u32) -> u32 {
    let mut digits = 1;
    let mut left = value / 10;
    while left > 0 {
        digits += 1;
        left /= 10;
    }
    digits
}

/// The character at `place` of `value` written out in decimal, most
/// significant first, or `None` past its end — computed arithmetically
/// rather than formatted, so drawing never allocates.
fn decimal_digit(value: u32, place: u32) -> Option<char> {
    let width = digits(value);
    if place >= width {
        return None;
    }
    let power = 10u32.pow(width - 1 - place);
    char::from_digit((value / power) % 10, 10)
}

#[cfg(test)]
mod tests {
    use super::*;
    use st2110_core::audio::{AudioFormat, SampleFormat};

    const RATE: u32 = 60;

    fn channel_ident(channels: u16) -> ChannelIdent {
        let format =
            AudioFormat::new(SampleFormat::L24, 48_000, channels).expect("a legal essence");
        let ident = Ident::new(&format, crate::tone::DEFAULT_FREQ_HZ, 0.5).expect("a legal ident");
        ChannelIdent::new(ident, format.sample_rate, RATE)
    }

    /// Frames of video that fall inside one cycle of the ident — every
    /// frame whose sample position is still in this cycle, and not the
    /// first of the next one, which would count channel 1's opening blink
    /// twice.
    fn frames_in_a_cycle(visual: &ChannelIdent) -> u64 {
        (visual.ident.cycle_samples() * u64::from(RATE)).div_ceil(48_000)
    }

    /// The acceptance criterion in one test: what the overlay shows on a
    /// frame is a pure function of that frame's position in the stream,
    /// and it is what the audio slot clock says at the same instant.
    #[test]
    fn what_is_on_screen_is_what_the_audio_slot_says() {
        let visual = channel_ident(16);
        for tick in 0..frames_in_a_cycle(&visual) {
            let at = tick * 48_000 / u64::from(RATE);
            assert_eq!(
                visual.shown(tick),
                visual.ident.slot_at(at),
                "frame {tick} shows something other than the channel sounding at sample {at}"
            );
        }
    }

    /// An hour into a run the numeral is still the beeps' own — the
    /// overlay inherits [`Ident`]'s exactness rather than counting frames
    /// itself.
    #[test]
    fn the_numeral_is_a_pure_function_of_the_frame_number() {
        let visual = channel_ident(8);
        let cycle_frames = visual.ident.cycle_samples() * u64::from(RATE) / 48_000;
        // A whole number of cycles, expressed in frames: 48000/60 is 800
        // samples a frame exactly, so the two clocks land together.
        let cycles = 3_600 * u64::from(RATE) / cycle_frames;
        let hour_ish = cycles * cycle_frames;
        for tick in (0..cycle_frames).step_by(7) {
            assert_eq!(
                visual.shown(hour_ish + tick),
                visual.shown(tick),
                "frame {tick} of the cycle drifted after an hour"
            );
        }
    }

    /// Channel *n*'s numeral blinks *n* times, counted the way an
    /// operator counts it: frame by frame, watching the picture.
    ///
    /// This is the end-to-end claim — at the frame rate a sender actually
    /// runs, a blink is several frames long and none of them is dropped.
    #[test]
    fn a_watcher_counting_frames_sees_n_blinks_of_n() {
        for channels in [2u16, 8, 16] {
            let visual = channel_ident(channels);
            let mut blinks = vec![0u32; usize::from(channels)];
            let mut was_lit = false;
            for tick in 0..frames_in_a_cycle(&visual) {
                let lit = match visual.shown(tick) {
                    Some(slot) => {
                        if slot.lit && !was_lit {
                            blinks[usize::from(slot.channel - 1)] += 1;
                        }
                        slot.lit
                    }
                    None => false,
                };
                was_lit = lit;
            }
            for (index, count) in blinks.iter().enumerate() {
                assert_eq!(
                    *count,
                    index as u32 + 1,
                    "at {channels} channels, channel {} blinked {count} times on the picture",
                    index + 1
                );
            }
        }
    }

    /// A blink lasts long enough to be seen at the rates this tool sends:
    /// half a 300 ms beat is 9 frames at 60 and 4 at 25, and a blink that
    /// rounded to one frame would be a flicker nobody could count.
    #[test]
    fn a_blink_lasts_several_frames_at_every_rate_the_tool_sends() {
        for rate in [25u32, 30, 50, 60] {
            let format = AudioFormat::new(SampleFormat::L24, 48_000, 4).unwrap();
            let ident = Ident::new(&format, crate::tone::DEFAULT_FREQ_HZ, 0.5).unwrap();
            let visual = ChannelIdent::new(ident, 48_000, rate);
            let lit = (0..u64::from(rate))
                .filter(|tick| visual.shown(*tick).is_some_and(|slot| slot.lit))
                .count();
            // Channel 1 blinks once in the first second, for half a beat.
            let expected = usize::try_from(u64::from(rate) * 150 / 1000).unwrap();
            assert!(
                lit + 1 >= expected && lit <= expected + 1,
                "at {rate} fps the first blink is {lit} frames, not about {expected}"
            );
        }
    }

    /// The plate is sized for the highest channel, so its geometry — and
    /// so the renderer's dirty span — is the same on every frame of a
    /// run, whatever numeral is up.
    ///
    /// Stated as the contract `crate::patterns` actually relies on: every
    /// pgroup `draw` writes is inside the pgroups
    /// [`ChannelIdent::plate_span`] declares, so a cached frame cannot
    /// keep a stale pixel the renderer never repacked.
    #[test]
    fn the_plate_does_not_move_or_resize_as_the_count_advances() {
        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;
        let per_row = (WIDTH / 2) as usize;
        let visual = channel_ident(16);
        let blank = vec![PixelGroup::default(); per_row];
        let mut drew_something = false;
        for row in 0..HEIGHT {
            // The pgroups the renderer will repack for this row — the
            // same arithmetic `dirty_span` does.
            let declared = visual.plate_span(row, WIDTH, HEIGHT).map(|pixels| {
                (pixels.start / 2) as usize..(pixels.end.div_ceil(2) as usize).min(per_row)
            });
            for tick in [0u64, 1, 37, 900, 4_321] {
                let mut groups = blank.clone();
                visual.draw(&mut groups, row, WIDTH, HEIGHT, tick);
                let touched: Vec<usize> = groups
                    .iter()
                    .zip(&blank)
                    .enumerate()
                    .filter(|(_, (drawn, was))| drawn != was)
                    .map(|(index, _)| index)
                    .collect();
                match &declared {
                    None => assert!(
                        touched.is_empty(),
                        "row {row} tick {tick} drew with no span declared"
                    ),
                    Some(declared) => {
                        for index in &touched {
                            assert!(
                                declared.contains(index),
                                "row {row} tick {tick}: pgroup {index} is outside the declared \
                                 {declared:?}"
                            );
                        }
                        drew_something |= !touched.is_empty();
                    }
                }
            }
        }
        assert!(drew_something, "the plate drew nothing anywhere");
    }

    /// The numeral is big: at least a quarter of the frame tall at every
    /// geometry this tool sends, which is what makes it readable on a
    /// confidence monitor across the bench.
    #[test]
    fn the_numeral_is_a_large_fraction_of_the_picture() {
        let visual = channel_ident(16);
        for (width, height) in [(1280u32, 720u32), (1920, 1080), (3840, 2160), (640, 360)] {
            let scale = visual.scale(width, height);
            let glyph_px = GLYPH_ROWS * scale;
            assert!(
                glyph_px * 4 >= height,
                "at {width}x{height} the numeral is {glyph_px} px of {height}: too small to read"
            );
            assert!(
                visual.plate(width, height).is_some(),
                "no plate fits {width}x{height}"
            );
        }
    }

    /// A frame too small for a legible numeral draws nothing at all,
    /// rather than an unreadable smudge across the picture.
    #[test]
    fn a_frame_too_small_for_a_numeral_gets_none() {
        let visual = channel_ident(16);
        let mut groups = vec![PixelGroup::default(); 8];
        visual.draw(&mut groups, 0, 16, 16, 0);
        assert_eq!(groups, vec![PixelGroup::default(); 8]);
        assert_eq!(visual.plate_span(0, 16, 16), None);
    }

    /// Every channel count an essence may declare, up to 64 — the
    /// two-digit numerals are the ones the centring and the digit
    /// arithmetic can break on, and 64 is the highest one anybody can
    /// ask for.
    ///
    /// Every channel's numeral has to actually *draw*: a digit the font
    /// or the centring lost would be a blank plate at the moment an
    /// operator is reading it.
    #[test]
    fn it_draws_every_channel_number_an_essence_can_ask_for() {
        const WIDTH: u32 = 640;
        const HEIGHT: u32 = 360;
        let per_row = (WIDTH / 2) as usize;
        for channels in [1u16, 9, 10, 16, st2110_core::audio::MAX_CHANNELS] {
            let visual = channel_ident(channels);
            // The first frame each channel's numeral is lit on — found by
            // reading the clock, which is arithmetic, so only one frame
            // per channel is ever rendered.
            let mut first_lit = vec![None; usize::from(channels)];
            for tick in 0..frames_in_a_cycle(&visual) {
                if let Some(slot) = visual.shown(tick).filter(|slot| slot.lit) {
                    first_lit[usize::from(slot.channel - 1)].get_or_insert(tick);
                }
            }
            for (index, tick) in first_lit.iter().enumerate() {
                let tick = tick.unwrap_or_else(|| {
                    panic!("channel {} of {channels} never lights up", index + 1)
                });
                let mut white = 0usize;
                for row in 0..HEIGHT {
                    if visual.plate_span(row, WIDTH, HEIGHT).is_none() {
                        continue;
                    }
                    let mut groups = vec![PixelGroup::default(); per_row];
                    visual.draw(&mut groups, row, WIDTH, HEIGHT, tick);
                    white += groups
                        .iter()
                        .map(|g| usize::from(g.y0 == LUMA_WHITE) + usize::from(g.y1 == LUMA_WHITE))
                        .sum::<usize>();
                }
                assert!(
                    white > 0,
                    "channel {} of {channels} drew a blank plate on frame {tick}",
                    index + 1
                );
            }
        }
    }

    #[test]
    fn a_number_is_written_out_most_significant_digit_first() {
        assert_eq!(decimal_digit(7, 0), Some('7'));
        assert_eq!(decimal_digit(7, 1), None);
        assert_eq!(decimal_digit(16, 0), Some('1'));
        assert_eq!(decimal_digit(16, 1), Some('6'));
        assert_eq!(decimal_digit(64, 1), Some('4'));
        assert_eq!((digits(1), digits(9), digits(10), digits(64)), (1, 1, 2, 2));
    }
}
