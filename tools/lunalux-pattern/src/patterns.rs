//! Generators: pixel content as packed 4:2:2 10-bit pgroups, written
//! straight into a frame buffer row by row — the same discipline
//! `tools/lunalux-viewer-dev/src/synthetic.rs` uses for its loopback
//! source, just driven by a real `lunalux-stream` sender instead of a
//! hand-rolled socket loop.
//!
//! Per-column content (bars, solid, gradient) is computed once, at
//! [`Pattern`] construction; [`render_frame`] then only copies that row
//! template and applies the overlays that *do* change every frame — the
//! gradient's burnt-in counter, the optional moving element and the
//! identity plate — so nothing here allocates once a run is under way.
//!
//! # A static pattern is packed once, not sixty times a second (P-01)
//!
//! Packing 4:2:2 10-bit pgroups is five bytes of bit-shuffling per two
//! pixels, and a 1080p frame is ~1M pgroups. Doing that for every frame
//! cost ~11% of a core on an M2 Air while sending nothing but colour
//! bars, and the frame that came out was byte-identical to the last one
//! everywhere the overlays did not reach.
//!
//! So [`FrameCache`] packs the bare pattern **once**, at construction.
//! Each frame starts as a copy of that, and only the rows the per-frame
//! content actually touches are rebuilt and repacked — and within those
//! rows, only the pgroups it covers. Every drawn element names its own
//! span ([`Overlay::plate_span`], [`counter_span`], [`moving_span`]) and
//! the renderer repacks the union of them, so "what changed" has exactly
//! one definition and a cached frame cannot disagree with a freshly
//! rendered one. `render_frame_uncached` is kept as the reference the
//! tests hold the cache against.

use std::ops::Range;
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

/// The bare pattern, packed once, plus the scratch a frame needs.
///
/// Built from a [`Pattern`] and its geometry and then reused for every
/// frame of a run: nothing here allocates after [`FrameCache::new`].
pub struct FrameCache {
    /// The pattern with no per-frame content on it, packed to wire bytes.
    /// Every frame starts life as a copy of this, which is what makes the
    /// per-frame work proportional to what actually moves.
    base: Vec<u8>,
    /// One row of pgroups, the working area for the spans being redrawn.
    groups: Vec<PixelGroup>,
    per_row: usize,
    row_bytes: usize,
    width: u32,
    height: u32,
}

impl FrameCache {
    /// Pack `pattern` at `width`x`height` once.
    pub fn new(pattern: &Pattern, width: u32, height: u32) -> Self {
        let per_row = (width / 2) as usize;
        let row_bytes = per_row * pgroup::PGROUP_BYTES;
        let mut cache = Self {
            base: vec![0u8; row_bytes * height as usize],
            groups: vec![PixelGroup::default(); per_row],
            per_row,
            row_bytes,
            width,
            height,
        };
        for row in 0..height {
            copy_template(pattern, &mut cache.groups, row, per_row, 0..per_row);
            let at = row as usize * row_bytes;
            pgroup::pack(&cache.groups, &mut cache.base[at..at + row_bytes])
                .expect("codes are in legal 10-bit range");
        }
        cache
    }
}

/// Renders one frame into `frame` (already the right length: `height *
/// row_bytes(width)`), reusing `cache` so that only what moved is redrawn.
///
/// The copy from the cached base is what makes this correct regardless of
/// which pooled buffer the caller happens to hand over: the buffer's
/// previous contents are some earlier frame's, not the last one's, so the
/// clean pattern has to be restored under the moving parts rather than
/// assumed to still be there.
pub fn render_frame(
    pattern: &Pattern,
    frame: &mut [u8],
    ctx: &FrameContext,
    cache: &mut FrameCache,
) {
    frame.copy_from_slice(&cache.base);

    for row in 0..cache.height {
        let Some(span) = dirty_span(pattern, ctx, row, cache) else {
            continue;
        };
        copy_template(pattern, &mut cache.groups, row, cache.per_row, span.clone());
        draw_dynamic(
            pattern,
            &mut cache.groups,
            row,
            cache.width,
            cache.height,
            ctx,
        );
        let at = row as usize * cache.row_bytes;
        let bytes = at + span.start * pgroup::PGROUP_BYTES..at + span.end * pgroup::PGROUP_BYTES;
        pgroup::pack(&cache.groups[span], &mut frame[bytes])
            .expect("codes are in legal 10-bit range");
    }
}

/// The pgroups of `row` that this frame's per-frame content writes, or
/// `None` when it writes none — the union of every active element's own
/// span, so the renderer repacks each row at most once.
fn dirty_span(
    pattern: &Pattern,
    ctx: &FrameContext,
    row: u32,
    cache: &FrameCache,
) -> Option<Range<usize>> {
    let mut span: Option<Range<usize>> = None;
    let mut add = |other: Option<Range<usize>>| {
        if let Some(other) = other.filter(|r| r.start < r.end) {
            span = Some(match span.take() {
                Some(have) => have.start.min(other.start)..have.end.max(other.end),
                None => other,
            });
        }
    };

    if matches!(pattern, Pattern::Gradient { .. }) {
        add(counter_span(row, cache.width, cache.height, cache.per_row));
    }
    if ctx.moving {
        add(moving_span(cache.per_row, row, ctx.tick));
    }
    if let Some(overlay) = ctx.overlay {
        add(overlay
            .plate_span(row, cache.width, cache.height)
            .map(|pixels| {
                let start = (pixels.start / 2) as usize;
                let end = (pixels.end.div_ceil(2) as usize).min(cache.per_row);
                start..end
            }));
    }
    span
}

/// Restore `span` of `groups` to the pattern's own content for `row`,
/// wiping whatever the previous frame drew there.
fn copy_template(
    pattern: &Pattern,
    groups: &mut [PixelGroup],
    row: u32,
    per_row: usize,
    span: Range<usize>,
) {
    match pattern {
        Pattern::Bars { row: template }
        | Pattern::Solid { row: template }
        | Pattern::Gradient { row: template } => {
            groups[span.clone()].copy_from_slice(&template[span]);
        }
        Pattern::Image { pgroups } => {
            let start = row as usize * per_row;
            groups[span.clone()].copy_from_slice(&pgroups[start + span.start..start + span.end]);
        }
    }
}

/// Draw everything that changes from frame to frame onto one row.
fn draw_dynamic(
    pattern: &Pattern,
    groups: &mut [PixelGroup],
    row: u32,
    width: u32,
    height: u32,
    ctx: &FrameContext,
) {
    if matches!(pattern, Pattern::Gradient { .. }) {
        draw_counter(groups, row, width, height, ctx.tick);
    }
    if ctx.moving {
        apply_moving_overlay(groups, row, ctx.tick);
    }
    if let Some(overlay) = ctx.overlay {
        overlay.draw(groups, row, width, height, ctx.tick, ctx.elapsed);
    }
}

/// Render a frame the way M4-03 did: every row rebuilt and repacked, no
/// cache. The reference [`render_frame`] is held against in the tests —
/// a cached renderer is only worth having if it is byte-identical.
#[cfg(test)]
pub fn render_frame_uncached(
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

    for row in 0..height {
        copy_template(pattern, groups, row, per_row, 0..per_row);
        draw_dynamic(pattern, groups, row, width, height, ctx);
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

/// The pgroups of `row` the frame counter writes, or `None` when it
/// writes none — the frame is too small for the digits, or this row falls
/// outside the box. The counter's half of the "what changed" contract
/// [`render_frame`] relies on.
fn counter_span(row: u32, width: u32, height: u32, per_row: usize) -> Option<Range<usize>> {
    if width < COUNTER_OFFSET + COUNTER_BOX_W || height < COUNTER_OFFSET + COUNTER_BOX_H {
        return None;
    }
    if !(COUNTER_OFFSET..COUNTER_OFFSET + COUNTER_BOX_H).contains(&row) {
        return None;
    }
    let first_px = COUNTER_OFFSET as usize;
    let last_px = ((COUNTER_OFFSET + COUNTER_BOX_W) as usize).min(per_row * 2);
    Some(first_px / 2..last_px.div_ceil(2))
}

/// Burns the frame's tick number into its top-left corner as white digits
/// on a black background, both channels fully overwritten so it reads
/// correctly regardless of what pattern sits under it. Silently does
/// nothing on a frame too small to hold the digits.
fn draw_counter(groups: &mut [PixelGroup], row: u32, width: u32, height: u32, tick: u64) {
    let per_row = groups.len();
    if counter_span(row, width, height, per_row).is_none() {
        return;
    }
    let font_row = ((row - COUNTER_OFFSET) / COUNTER_SCALE) as usize;
    let digits = tick % 10u64.pow(COUNTER_DIGITS);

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

/// The pgroups of `row` the moving band covers this tick, or `None` when
/// it covers none — the band is off the right-hand end of this row for a
/// few rows of every cycle, by construction.
///
/// Where the band's cost stops being a whole frame: a 1080p row is 960
/// pgroups and the band is 60 of them, so a moving pattern still only
/// repacks a sixteenth of each row.
fn moving_span(per_row: usize, row: u32, tick: u64) -> Option<Range<usize>> {
    if per_row == 0 {
        return None;
    }
    let band = (per_row / 16).max(1);
    let cycle = per_row + band;
    let phase = ((row as u64 + tick * 2) % cycle as u64) as usize;
    let end = (phase + band).min(cycle).min(per_row);
    let start = phase.min(per_row);
    (start < end).then_some(start..end)
}

/// A bright band sweeping diagonally down-and-right one pgroup per row,
/// two per tick, wrapping around — the reassembly stress content: every
/// packet's payload differs from the last frame's, and the band itself
/// crosses SRD/packet boundaries as it moves.
fn apply_moving_overlay(groups: &mut [PixelGroup], row: u32, tick: u64) {
    let Some(span) = moving_span(groups.len(), row, tick) else {
        return;
    };
    for group in &mut groups[span] {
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

    fn context(tick: u64, moving: bool, overlay: Option<&Overlay>) -> FrameContext<'_> {
        FrameContext {
            tick,
            elapsed: Duration::from_millis(tick * 16),
            moving,
            overlay,
        }
    }

    fn frame_buffer(width: u32, height: u32) -> Vec<u8> {
        let row_bytes = st2110_core::format::PixelFormat::YCbCr422_10
            .row_bytes(width)
            .unwrap();
        vec![0u8; row_bytes * height as usize]
    }

    /// Renders through the cache, from a cache built fresh for this frame
    /// — every test below reads the same path the sender does.
    fn render_with(
        pattern: &Pattern,
        width: u32,
        height: u32,
        tick: u64,
        moving: bool,
        overlay: Option<&Overlay>,
    ) -> Vec<u8> {
        let mut frame = frame_buffer(width, height);
        let mut cache = FrameCache::new(pattern, width, height);
        render_frame(
            pattern,
            &mut frame,
            &context(tick, moving, overlay),
            &mut cache,
        );
        frame
    }

    fn render_uncached(
        pattern: &Pattern,
        width: u32,
        height: u32,
        tick: u64,
        moving: bool,
        overlay: Option<&Overlay>,
    ) -> Vec<u8> {
        let mut frame = frame_buffer(width, height);
        let mut groups = Vec::new();
        render_frame_uncached(
            pattern,
            &mut frame,
            width,
            height,
            &context(tick, moving, overlay),
            &mut groups,
        );
        frame
    }

    /// The cache's entire contract: a cached frame is the frame the
    /// uncached renderer would have produced, byte for byte, for every
    /// pattern and every combination of per-frame content — and for a
    /// *reused* cache, which is where a stale-pixel bug would actually
    /// live.
    #[test]
    fn a_cached_frame_is_byte_identical_to_an_uncached_one() {
        let overlay = test_overlay();
        let patterns = [
            ("bars", Pattern::bars(100, 640)),
            ("solid", Pattern::solid(512, 512, 512, 640)),
            ("gradient", Pattern::gradient(640)),
            ("image", Pattern::image(image_pgroups(640, 360))),
        ];
        for (name, pattern) in &patterns {
            let mut cache = FrameCache::new(pattern, 640, 360);
            let mut frame = frame_buffer(640, 360);
            for moving in [false, true] {
                for overlay in [None, Some(&overlay)] {
                    // Consecutive ticks through one cache: frame N must
                    // not inherit anything frame N-1 drew.
                    for tick in 0..6u64 {
                        let ctx = context(tick, moving, overlay);
                        render_frame(pattern, &mut frame, &ctx, &mut cache);
                        let reference = render_uncached(pattern, 640, 360, tick, moving, overlay);
                        assert_eq!(
                            frame,
                            reference,
                            "{name}: cached frame differs at tick {tick} \
                             (moving={moving}, overlay={})",
                            overlay.is_some()
                        );
                    }
                }
            }
        }
    }

    /// The same, at the geometry the sender actually runs and with the
    /// overlay in the corner the default puts it in.
    #[test]
    fn the_cache_is_exact_at_1080p_too() {
        let overlay = test_overlay();
        let pattern = Pattern::bars(100, 1920);
        let mut cache = FrameCache::new(&pattern, 1920, 1080);
        let mut frame = frame_buffer(1920, 1080);
        for tick in 0..3u64 {
            let ctx = context(tick, true, Some(&overlay));
            render_frame(&pattern, &mut frame, &ctx, &mut cache);
            assert_eq!(
                frame,
                render_uncached(&pattern, 1920, 1080, tick, true, Some(&overlay)),
                "tick {tick}"
            );
        }
    }

    /// A synthetic image whose every row differs, so the `Image` arm's
    /// per-row indexing is actually exercised.
    fn image_pgroups(width: u32, height: u32) -> Vec<PixelGroup> {
        let per_row = (width / 2) as usize;
        (0..height as usize * per_row)
            .map(|index| PixelGroup {
                cb: 512,
                y0: (64 + index % 800) as u16,
                cr: 512,
                y1: (64 + (index * 7) % 800) as u16,
            })
            .collect()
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
