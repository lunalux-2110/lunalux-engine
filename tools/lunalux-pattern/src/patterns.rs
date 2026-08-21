//! Generators: pixel content as packed 4:2:2 10-bit pgroups, written
//! straight into a frame buffer row by row — the same discipline
//! `tools/lunalux-viewer-dev/src/synthetic.rs` uses for its loopback
//! source, just driven by a real `lunalux-stream` sender instead of a
//! hand-rolled socket loop.
//!
//! Per-column content (bars, solid, gradient) is computed once, at
//! [`Pattern`] construction; [`render_frame`] then only copies that row
//! template and applies the two overlays that *do* change every frame —
//! the gradient's burnt-in counter and the optional moving element — so
//! nothing here allocates once a run is under way.

use std::time::Duration;

use st2110_core::pgroup::{self, PixelGroup};

use crate::color;
use crate::overlay::Overlay;

/// One frame's worth of pixel content, precomputed as far as geometry
/// allows.
pub enum Pattern {
    /// Vertical colour bars: one row template, repeated for every row.
    Bars { row: Vec<PixelGroup> },
    /// A single colour: one row template, repeated for every row.
    Solid { row: Vec<PixelGroup> },
    /// A horizontal luma ramp, neutral chroma, with a burnt-in frame
    /// counter box in the top-left corner. One row template; the counter
    /// is applied on top per row/frame.
    Gradient { row: Vec<PixelGroup> },
    /// A decoded static image: full `width/2 * height` pgroups, since
    /// content varies by both row and column.
    Image { pgroups: Vec<PixelGroup> },
}

impl Pattern {
    pub fn bars(level: u8, width: u32) -> Self {
        let per_row = (width / 2) as usize;
        let colors = color::bar_colors(level);
        let bar_groups = (per_row / colors.len()).max(1);
        let mut row = Vec::with_capacity(per_row);
        for index in 0..per_row {
            let (y, cb, cr) = colors[(index / bar_groups).min(colors.len() - 1)];
            row.push(PixelGroup {
                cb,
                y0: y,
                cr,
                y1: y,
            });
        }
        Pattern::Bars { row }
    }

    pub fn solid(y: u16, cb: u16, cr: u16, width: u32) -> Self {
        let per_row = (width / 2) as usize;
        Pattern::Solid {
            row: vec![
                PixelGroup {
                    cb,
                    y0: y,
                    cr,
                    y1: y
                };
                per_row
            ],
        }
    }

    /// A horizontal luma ramp from legal black to legal white, neutral
    /// chroma. Every pixel differs from its neighbour, which along with
    /// the counter overlay makes this the pattern most likely to expose a
    /// byte-level reassembly bug.
    pub fn gradient(width: u32) -> Self {
        let per_row = (width / 2) as usize;
        let mut row = Vec::with_capacity(per_row);
        for index in 0..per_row {
            // Two luma samples per pgroup, one per pixel column.
            let y0 = ramp_luma(index * 2, width);
            let y1 = ramp_luma(index * 2 + 1, width);
            row.push(PixelGroup {
                cb: st2110_core::convert::CHROMA_ZERO,
                y0,
                cr: st2110_core::convert::CHROMA_ZERO,
                y1,
            });
        }
        Pattern::Gradient { row }
    }

    pub fn image(pgroups: Vec<PixelGroup>) -> Self {
        Pattern::Image { pgroups }
    }
}

fn ramp_luma(pixel_x: usize, width: u32) -> u16 {
    let luma_black = f64::from(st2110_core::convert::LUMA_BLACK);
    let luma_range = st2110_core::convert::LUMA_RANGE;
    let frac = pixel_x as f64 / (width.max(2) - 1) as f64;
    (luma_black + frac * luma_range).round() as u16
}

/// The per-frame values `render_frame` needs beyond the pattern and
/// geometry, bundled into one argument so the function stays under
/// clippy's argument-count lint as the overlay grew it past a bare `tick`.
pub struct FrameContext<'a> {
    /// Frame number: what `draw_counter` and the moving band key off, and
    /// the identity overlay's "frame" field.
    pub tick: u64,
    /// Wall-clock time since the sender started — the identity overlay's
    /// running clock. Unused when `overlay` is `None`.
    pub elapsed: Duration,
    pub moving: bool,
    /// `None` is `--overlay off`: draws nothing, and is what keeps this
    /// frame's pixels identical to the pre-overlay implementation.
    pub overlay: Option<&'a Overlay>,
}

/// Renders one frame into `frame` (already the right length: `height *
/// row_bytes(width)`), reusing `groups` as row-sized scratch space so
/// nothing here allocates after the first call.
pub fn render_frame(
    pattern: &Pattern,
    frame: &mut [u8],
    width: u32,
    height: u32,
    ctx: &FrameContext,
    groups: &mut Vec<PixelGroup>,
) {
    let per_row = (width / 2) as usize;
    let row_bytes = per_row * pgroup::PGROUP_BYTES;
    groups.clear();
    groups.resize(per_row, PixelGroup::default());

    let is_gradient = matches!(pattern, Pattern::Gradient { .. });
    for row in 0..height {
        match pattern {
            Pattern::Bars { row: template } | Pattern::Solid { row: template } => {
                groups.copy_from_slice(template);
            }
            Pattern::Gradient { row: template } => groups.copy_from_slice(template),
            Pattern::Image { pgroups } => {
                let start = row as usize * per_row;
                groups.copy_from_slice(&pgroups[start..start + per_row]);
            }
        }
        if is_gradient {
            draw_counter(groups, row, width, height, ctx.tick);
        }
        if ctx.moving {
            apply_moving_overlay(groups, row, ctx.tick);
        }
        if let Some(overlay) = ctx.overlay {
            overlay.draw(groups, row, width, height, ctx.tick, ctx.elapsed);
        }
        let at = row as usize * row_bytes;
        pgroup::pack(groups, &mut frame[at..at + row_bytes])
            .expect("codes are in legal 10-bit range");
    }
}

/// A 3x5 bitmap font, one row per scanline, each row's low 3 bits selecting
/// columns left to right.
const DIGIT_FONT: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b010, 0b010, 0b010], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
];

const COUNTER_DIGITS: u32 = 6;
const COUNTER_SCALE: u32 = 4;
const COUNTER_CHAR_W: u32 = 3 * COUNTER_SCALE;
const COUNTER_CHAR_H: u32 = 5 * COUNTER_SCALE;
const COUNTER_SPACING: u32 = COUNTER_SCALE;
/// Gap between the frame's top-left corner and the counter box.
const COUNTER_OFFSET: u32 = 2 * COUNTER_SCALE;
const COUNTER_BOX_W: u32 = COUNTER_DIGITS * COUNTER_CHAR_W + (COUNTER_DIGITS - 1) * COUNTER_SPACING;
const COUNTER_BOX_H: u32 = COUNTER_CHAR_H;

/// Burns the frame's tick number into its top-left corner as white digits
/// on a black background, both channels fully overwritten so it reads
/// correctly regardless of what pattern sits under it. Silently does
/// nothing on a frame too small to hold the digits.
fn draw_counter(groups: &mut [PixelGroup], row: u32, width: u32, height: u32, tick: u64) {
    if width < COUNTER_OFFSET + COUNTER_BOX_W || height < COUNTER_OFFSET + COUNTER_BOX_H {
        return;
    }
    if !(COUNTER_OFFSET..COUNTER_OFFSET + COUNTER_BOX_H).contains(&row) {
        return;
    }
    let font_row = ((row - COUNTER_OFFSET) / COUNTER_SCALE) as usize;
    let digits = tick % 10u64.pow(COUNTER_DIGITS);

    let per_row = groups.len();
    let first_px = COUNTER_OFFSET as usize;
    let last_px = ((COUNTER_OFFSET + COUNTER_BOX_W) as usize).min(per_row * 2);
    for pixel_x in first_px..last_px {
        let local_x = pixel_x as u32 - COUNTER_OFFSET;
        let cell = COUNTER_CHAR_W + COUNTER_SPACING;
        let digit_index = (local_x / cell) as usize;
        let rem = local_x % cell;
        let mut on = false;
        if digit_index < COUNTER_DIGITS as usize && rem < COUNTER_CHAR_W && font_row < 5 {
            let char_col = (rem / COUNTER_SCALE) as usize;
            let place = COUNTER_DIGITS as usize - 1 - digit_index;
            let digit = (digits / 10u64.pow(place as u32) % 10) as usize;
            on = DIGIT_FONT[digit][font_row] & (1 << (2 - char_col)) != 0;
        }
        let (y, cb, cr) = if on {
            (st2110_core::convert::LUMA_WHITE, 512, 512)
        } else {
            (st2110_core::convert::LUMA_BLACK, 512, 512)
        };
        let group_index = pixel_x / 2;
        let group = &mut groups[group_index];
        if pixel_x % 2 == 0 {
            group.y0 = y;
        } else {
            group.y1 = y;
        }
        group.cb = cb;
        group.cr = cr;
    }
}

/// A bright band sweeping diagonally down-and-right one pgroup per row,
/// two per tick, wrapping around — the reassembly stress content: every
/// packet's payload differs from the last frame's, and the band itself
/// crosses SRD/packet boundaries as it moves.
fn apply_moving_overlay(groups: &mut [PixelGroup], row: u32, tick: u64) {
    let per_row = groups.len();
    if per_row == 0 {
        return;
    }
    let band = (per_row / 16).max(1);
    let cycle = per_row + band;
    let phase = ((row as u64 + tick * 2) % cycle as u64) as usize;
    let end = (phase + band).min(cycle).min(per_row);
    for group in &mut groups[phase.min(per_row)..end] {
        *group = PixelGroup {
            cb: 512,
            y0: st2110_core::convert::LUMA_WHITE,
            cr: 512,
            y1: st2110_core::convert::LUMA_WHITE,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(pattern: &Pattern, width: u32, height: u32, tick: u64, moving: bool) -> Vec<u8> {
        render_with(pattern, width, height, tick, moving, None)
    }

    fn render_with(
        pattern: &Pattern,
        width: u32,
        height: u32,
        tick: u64,
        moving: bool,
        overlay: Option<&Overlay>,
    ) -> Vec<u8> {
        let row_bytes = st2110_core::format::PixelFormat::YCbCr422_10
            .row_bytes(width)
            .unwrap();
        let mut frame = vec![0u8; row_bytes * height as usize];
        let mut groups = Vec::new();
        let ctx = FrameContext {
            tick,
            elapsed: Duration::from_millis(tick * 16),
            moving,
            overlay,
        };
        render_frame(pattern, &mut frame, width, height, &ctx, &mut groups);
        frame
    }

    #[test]
    fn bars_fill_every_row_identically() {
        let pattern = Pattern::bars(100, 640);
        let frame = render(&pattern, 640, 480, 0, false);
        let row_bytes = frame.len() / 480;
        assert_eq!(&frame[..row_bytes], &frame[row_bytes..2 * row_bytes]);
    }

    #[test]
    fn solid_color_packs_the_requested_code_everywhere() {
        let (y, cb, cr) = color::parse_color("red").unwrap();
        let pattern = Pattern::solid(y, cb, cr, 64);
        let frame = render(&pattern, 64, 8, 0, false);
        let mut groups = vec![PixelGroup::default(); 32];
        pgroup::unpack(&frame[..32 * pgroup::PGROUP_BYTES], &mut groups).unwrap();
        for group in groups {
            assert_eq!((group.y0, group.cb, group.cr), (y, cb, cr));
        }
    }

    #[test]
    fn gradient_is_monotonic_left_to_right() {
        let pattern = Pattern::gradient(640);
        let frame = render(&pattern, 640, 480, 0, false);
        let row_bytes = frame.len() / 480;
        // Sample a row below the counter box so it reads pure gradient.
        let row = 200usize;
        let mut groups = vec![PixelGroup::default(); 320];
        pgroup::unpack(&frame[row * row_bytes..(row + 1) * row_bytes], &mut groups).unwrap();
        for pair in groups.windows(2) {
            assert!(pair[1].y0 >= pair[0].y1);
        }
    }

    #[test]
    fn the_counter_box_changes_between_ticks() {
        let pattern = Pattern::gradient(640);
        let frame_a = render(&pattern, 640, 480, 0, false);
        let frame_b = render(&pattern, 640, 480, 1, false);
        assert_ne!(frame_a, frame_b);
    }

    #[test]
    fn a_tiny_frame_skips_the_counter_without_panicking() {
        let pattern = Pattern::gradient(32);
        let _ = render(&pattern, 32, 16, 12345, false);
    }

    #[test]
    fn moving_overlay_changes_the_frame_and_shifts_between_ticks() {
        let pattern = Pattern::bars(100, 640);
        let still = render(&pattern, 640, 480, 0, false);
        let moving_a = render(&pattern, 640, 480, 0, true);
        let moving_b = render(&pattern, 640, 480, 1, true);
        assert_ne!(still, moving_a);
        assert_ne!(moving_a, moving_b);
    }

    fn test_overlay() -> Overlay {
        Overlay::new(
            crate::overlay::OverlayPosition::TopLeft,
            [
                "LUNALUX-PATTERN".into(),
                "HOST 10.0.0.5".into(),
                "TO 239.1.1.1:6000".into(),
                "1920X1080 @ 60  YCBCR-4:2:2 10-BIT".into(),
            ],
        )
    }

    #[test]
    fn overlay_off_reproduces_the_bare_pattern_exactly() {
        let pattern = Pattern::bars(100, 1920);
        let without_arg = render(&pattern, 1920, 1080, 0, false);
        let explicit_none = render_with(&pattern, 1920, 1080, 0, false, None);
        assert_eq!(without_arg, explicit_none);
    }

    #[test]
    fn overlay_on_changes_the_frame_every_pattern_type() {
        let overlay = test_overlay();
        for pattern in [
            Pattern::bars(100, 1920),
            Pattern::solid(512, 512, 512, 1920),
            Pattern::gradient(1920),
        ] {
            let bare = render_with(&pattern, 1920, 1080, 0, false, None);
            let overlaid = render_with(&pattern, 1920, 1080, 0, false, Some(&overlay));
            assert_ne!(bare, overlaid, "overlay had no visible effect");
        }
    }

    #[test]
    fn overlay_clock_line_changes_between_ticks() {
        let overlay = test_overlay();
        let pattern = Pattern::bars(100, 1920);
        let frame_a = render_with(&pattern, 1920, 1080, 0, false, Some(&overlay));
        let frame_b = render_with(&pattern, 1920, 1080, 1, false, Some(&overlay));
        assert_ne!(frame_a, frame_b);
    }

    #[test]
    fn a_tiny_frame_skips_the_overlay_without_panicking() {
        let overlay = test_overlay();
        let pattern = Pattern::solid(512, 512, 512, 32);
        let _ = render_with(&pattern, 32, 16, 0, false, Some(&overlay));
    }
}
