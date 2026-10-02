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
//!
//! # Movement is an offset, not a re-render (G-01)
//!
//! [`Pattern::Grid`] scrolls, and it obeys the paragraph above rather
//! than making an exception to it. A vertical scroll is a shift of whole
//! rows, so the base buffer holds a whole number of the grid's *vertical
//! periods* — enough rows that the pattern repeats exactly at the end of
//! it — and each frame is a `height`-row window into that buffer starting
//! at [`scroll_offset`]. Composing a frame is one `copy_from_slice`, or
//! two when the window wraps round the buffer's end; the grid itself is
//! packed once, at [`FrameCache::new`], exactly like every static pattern
//! here. `FrameCache`'s one-frame assumption is the only thing this
//! changed — the sender's acquire/fill/submit loop did not move.

use std::ops::Range;
use std::time::Duration;

use st2110_core::pgroup::{self, PixelGroup};

use crate::channel_ident::ChannelIdent;
use crate::color;
use crate::latency::Latency;
use crate::overlay::Overlay;
use crate::sync_test::SyncTest;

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
    /// A grid of white lines over a dark field, scrolling vertically.
    ///
    /// Two row templates are enough for it: a row that falls on a
    /// horizontal line is solid across its whole width, and every other
    /// row is the dark field with the vertical lines standing in it.
    /// Which one a row gets is [`on_grid_line`]'s answer for that row,
    /// and that answer repeats every `period` rows — the fact the
    /// scrolling cache is built on.
    /// The beep-and-flash A/V sync reference (G-03): legal black with a
    /// line of circles on it, one lighting per blip, and optionally a ball
    /// landing on each.
    ///
    /// Everything it draws moves, so the base is one black row and the
    /// whole signal is per-frame content — which is also why the unlit
    /// circles are drawn each frame rather than baked into the base: they
    /// fall inside the dirty span the lit ones already force, so drawing
    /// them costs nothing and keeps "what is on the screen" in one
    /// function instead of two.
    SyncTest {
        /// Legal black, full width.
        row: Vec<PixelGroup>,
        test: SyncTest,
    },
    /// The latency reference (LAT-01): a large counter and a bar that
    /// steps once per frame, for reading the delay between two tiles of
    /// the same source.
    ///
    /// Its still parts — the ruler and its numbers — vary down the frame,
    /// so like [`Pattern::Image`] it keeps a whole frame of pgroups rather
    /// than a row template; everything that moves is drawn per frame.
    Latency {
        pgroups: Vec<PixelGroup>,
        latency: Latency,
    },
    Grid {
        /// A row lying on a horizontal line: solid, full width.
        line_row: Vec<PixelGroup>,
        /// A row between horizontal lines: dark, with the vertical lines.
        field_row: Vec<PixelGroup>,
        /// Pixels between one line and the next.
        pitch: u32,
        /// Minor line width in pixels; a major line is twice this.
        thickness: u32,
        /// Rows the grid moves down per frame. Negative scrolls up; zero
        /// holds it still, which is a legal thing to ask for and the
        /// cheapest case of all.
        scroll: i32,
        /// Rows after which the grid repeats itself exactly:
        /// `pitch * GRID_MAJOR_EVERY`, since the major lines are what
        /// makes one line different from the next.
        period: u32,
    },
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

    /// The latency pattern, its still parts painted once here.
    pub fn latency(latency: Latency, width: u32, height: u32) -> Self {
        let mut pgroups = vec![PixelGroup::default(); (width / 2) as usize * height as usize];
        latency.paint_static(&mut pgroups);
        Pattern::Latency { pgroups, latency }
    }

    /// A grid of white lines over legal black, `pitch` pixels apart,
    /// moving `scroll` rows down the frame each frame.
    ///
    /// Movement is the point of it: a still pattern hides a repeated or
    /// dropped frame and a moving one shows every one. Every
    /// [`GRID_MAJOR_EVERY`]-th line is drawn twice as thick so there is a
    /// coarse reference to read that movement against — a stalled frame
    /// reads as a major line that failed to advance, which is legible at
    /// a glance in a way an unbroken field of identical lines is not.
    ///
    /// `pitch` is clamped up to [`GRID_MIN_PITCH`]: below that a major
    /// line meets its neighbour and the "grid" is a solid field.
    /// The sync-test pattern: `test` already knows the geometry, having
    /// had to refuse one it could not draw itself into.
    pub fn sync_test(width: u32, test: SyncTest) -> Self {
        let (y, cb, cr) = (st2110_core::convert::LUMA_BLACK, 512, 512);
        Pattern::SyncTest {
            row: vec![
                PixelGroup {
                    cb,
                    y0: y,
                    cr,
                    y1: y
                };
                (width / 2) as usize
            ],
            test,
        }
    }

    pub fn grid(width: u32, pitch: u32, scroll: i32) -> Self {
        let per_row = (width / 2) as usize;
        let pitch = pitch.max(GRID_MIN_PITCH);
        let thickness = grid_thickness(pitch);
        let line = PixelGroup {
            cb: st2110_core::convert::CHROMA_ZERO,
            y0: st2110_core::convert::LUMA_WHITE,
            cr: st2110_core::convert::CHROMA_ZERO,
            y1: st2110_core::convert::LUMA_WHITE,
        };
        let field = PixelGroup {
            cb: st2110_core::convert::CHROMA_ZERO,
            y0: st2110_core::convert::LUMA_BLACK,
            cr: st2110_core::convert::CHROMA_ZERO,
            y1: st2110_core::convert::LUMA_BLACK,
        };
        // Neutral chroma everywhere, lines included: in 4:2:2 the two
        // pixels of a pgroup share one Cb/Cr pair, so a coloured line
        // landing on an odd column would tint its neighbour. A
        // monochrome grid has no such edge case to get wrong.
        let mut field_row = vec![field; per_row];
        for (index, group) in field_row.iter_mut().enumerate() {
            let x0 = (index * 2) as u32;
            if on_grid_line(x0, pitch, thickness) {
                group.y0 = st2110_core::convert::LUMA_WHITE;
            }
            if on_grid_line(x0 + 1, pitch, thickness) {
                group.y1 = st2110_core::convert::LUMA_WHITE;
            }
        }
        Pattern::Grid {
            line_row: vec![line; per_row],
            field_row,
            pitch,
            thickness,
            scroll,
            period: pitch * GRID_MAJOR_EVERY,
        }
    }
}

/// Every fourth line is a major one, drawn twice as thick — and the reason
/// the grid's vertical period is four pitches rather than one.
const GRID_MAJOR_EVERY: u32 = 4;

/// The narrowest spacing that still reads as a grid: below it a major line
/// and its neighbour touch. `--pitch` is validated against it on the way
/// in, and [`Pattern::grid`] clamps to it so no caller can construct a
/// pattern that is a solid white field.
pub const GRID_MIN_PITCH: u32 = 4;

/// Minor line width at this spacing: one pixel up to a 32-pixel pitch,
/// then proportional, so the grid survives a viewer scaling 1080p down
/// into a window rather than dissolving into aliasing.
fn grid_thickness(pitch: u32) -> u32 {
    (pitch / 32).max(1)
}

/// Whether `coord` — a pixel column, or a row of the *unscrolled* grid —
/// falls on a line.
///
/// Periodic in `pitch * GRID_MAJOR_EVERY` by construction, which is what
/// lets [`FrameCache`] wrap a window round the end of its base buffer
/// without putting a seam in the picture.
fn on_grid_line(coord: u32, pitch: u32, thickness: u32) -> bool {
    let width = if (coord / pitch).is_multiple_of(GRID_MAJOR_EVERY) {
        thickness * 2
    } else {
        thickness
    };
    coord % pitch < width
}

/// Rows the pregenerated base buffer holds: one frame for a pattern that
/// does not move, and for the scrolling grid the smallest whole number of
/// grid periods that covers a frame.
///
/// The "whole number of periods" is what makes the scroll seamless. A
/// frame is a `height`-row window of the base that wraps round its end
/// (see [`FrameCache::compose`]), and that wrap only lands where the
/// grid's own repeat lands if the buffer is an exact multiple of the
/// period. At least one period long as well, so a frame shorter than the
/// period still has a buffer to wrap inside.
fn base_rows(pattern: &Pattern, height: u32) -> u32 {
    match pattern {
        Pattern::Grid { period, .. } => height.next_multiple_of(*period).max(*period),
        _ => height,
    }
}

/// Which row of the base buffer this frame's window starts at, and 0 for
/// every pattern that does not move.
///
/// The window walks *backwards* up the buffer as `tick` grows, because
/// `--scroll` is stated the way a viewer sees it — a positive scroll moves
/// the picture down the screen, so the content shown at the top of frame N
/// is what sat `scroll` rows above it in frame N-1.
///
/// This is the entire per-frame cost of movement (P-01) — the pixels it
/// selects were packed once, at [`FrameCache::new`].
fn scroll_offset(pattern: &Pattern, tick: u64, height: u32) -> u32 {
    let Pattern::Grid { scroll, .. } = pattern else {
        return 0;
    };
    if *scroll == 0 {
        return 0;
    }
    let rows = i64::from(base_rows(pattern, height));
    // `tick` is reduced before the multiply rather than after, so no run
    // is long enough to overflow it: `(tick % rows) * scroll` is congruent
    // to `tick * scroll` modulo `rows`, which is all that is being asked
    // for. `rem_euclid` is what turns either sign into an index inside the
    // buffer instead of a negative one.
    let shift = (tick % rows as u64) as i64 * -i64::from(*scroll);
    shift.rem_euclid(rows) as u32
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
    /// The blinking channel numeral, under `--tone-ident` (AUD-02).
    /// `None` for every other essence — there is no channel to name, and
    /// nothing is drawn.
    pub ident: Option<&'a ChannelIdent>,
}

/// The bare pattern, packed once, plus the scratch a frame needs.
///
/// Built from a [`Pattern`] and its geometry and then reused for every
/// frame of a run: nothing here allocates after [`FrameCache::new`].
pub struct FrameCache {
    /// The pattern with no per-frame content on it, packed to wire bytes.
    /// Every frame starts life as a copy of a window of this, which is
    /// what makes the per-frame work proportional to what actually moves.
    base: Vec<u8>,
    /// Rows `base` holds — one frame's worth for a pattern that stays
    /// still, and a whole number of grid periods (at least a frame) for
    /// one that scrolls. See [`base_rows`].
    base_rows: u32,
    /// One row of pgroups, the working area for the spans being redrawn.
    groups: Vec<PixelGroup>,
    per_row: usize,
    row_bytes: usize,
    width: u32,
    height: u32,
    /// The identity overlay's unchanging rows are in `base` (LX-14): only
    /// its [`changing_span`](Overlay::changing_span) is redrawn per frame.
    overlay_baked: bool,
}

impl FrameCache {
    /// Pack `pattern` at `width`x`height` once — or, for a pattern that
    /// scrolls, pack one full period of it once ([`base_rows`]). The
    /// sender always builds [`with_overlay`](Self::with_overlay); this is
    /// the tests' shorthand for a run with `--overlay off`.
    #[cfg(test)]
    pub fn new(pattern: &Pattern, width: u32, height: u32) -> Self {
        Self::with_overlay(pattern, width, height, None)
    }

    /// [`new`](Self::new), with the parts of `overlay` that never change
    /// packed into the base as well, so a frame redraws only the clock line
    /// and the sweep (LX-14). Every frame rendered through this cache must
    /// carry this same overlay in its [`FrameContext`].
    ///
    /// A pattern that scrolls is packed without it: its base is a strip
    /// the frame's window slides along, and a plate baked into the strip
    /// would slide with the picture. There the plate is redrawn whole every
    /// frame, as before.
    pub fn with_overlay(
        pattern: &Pattern,
        width: u32,
        height: u32,
        overlay: Option<&Overlay>,
    ) -> Self {
        let per_row = (width / 2) as usize;
        let row_bytes = per_row * pgroup::PGROUP_BYTES;
        let base_rows = base_rows(pattern, height);
        let mut cache = Self {
            base: vec![0u8; row_bytes * base_rows as usize],
            base_rows,
            groups: vec![PixelGroup::default(); per_row],
            per_row,
            row_bytes,
            width,
            height,
            overlay_baked: false,
        };
        let scrolls = matches!(pattern, Pattern::Grid { scroll, .. } if *scroll != 0);
        let bake = overlay.filter(|_| !scrolls);
        cache.overlay_baked = bake.is_some();
        for row in 0..base_rows {
            copy_template(pattern, &mut cache.groups, row, per_row, 0..per_row);
            if let Some(overlay) = bake {
                if overlay.changing_span(row, width, height).is_none() {
                    // Tick and clock do not reach these rows; zero is any frame's.
                    overlay.draw(&mut cache.groups, row, width, height, 0, Duration::ZERO);
                }
            }
            let at = row as usize * row_bytes;
            pgroup::pack(&cache.groups, &mut cache.base[at..at + row_bytes])
                .expect("codes are in legal 10-bit range");
        }
        cache
    }

    /// Lay this frame's window of the base buffer into `frame`: the
    /// `height` rows starting at `offset`, wrapping round the end of the
    /// buffer if it runs off it.
    ///
    /// One `copy_from_slice` when the window doesn't wrap, two when it
    /// does — a frame's worth of bytes either way, which is why a
    /// scrolling pattern costs the same order as a still one.
    fn compose(&self, frame: &mut [u8], offset: u32) {
        let at = offset as usize * self.row_bytes;
        let to_the_end = self.base.len() - at;
        if to_the_end >= frame.len() {
            frame.copy_from_slice(&self.base[at..at + frame.len()]);
        } else {
            let wrapped = frame.len() - to_the_end;
            let (head, tail) = frame.split_at_mut(to_the_end);
            head.copy_from_slice(&self.base[at..]);
            tail.copy_from_slice(&self.base[..wrapped]);
        }
    }

    /// Which row of the base buffer frame row `row` was composed from —
    /// the row a redrawn span has to be restored to, so what shows under
    /// a static overlay is the scrolled grid and not the unscrolled one.
    fn source_row(&self, row: u32, offset: u32) -> u32 {
        if self.base_rows == 0 {
            return row;
        }
        (row + offset) % self.base_rows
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
    // Where this frame sits in a scrolling pattern; 0, and so a plain
    // whole-buffer copy, for every pattern that stays still.
    debug_assert!(
        !cache.overlay_baked || ctx.overlay.is_some(),
        "a cache with the overlay baked in renders frames that carry it"
    );
    let offset = scroll_offset(pattern, ctx.tick, cache.height);
    cache.compose(frame, offset);

    for row in 0..cache.height {
        let Some(span) = dirty_span(pattern, ctx, row, cache) else {
            continue;
        };
        let source = cache.source_row(row, offset);
        copy_template(
            pattern,
            &mut cache.groups,
            source,
            cache.per_row,
            span.clone(),
        );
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
    if let Pattern::SyncTest { test, .. } = pattern {
        add(test.dirty_span(row, cache.per_row, ctx.tick));
    }
    if let Pattern::Latency { latency, .. } = pattern {
        add(latency.dirty_span(row, cache.per_row, ctx.tick));
    }
    if ctx.moving {
        add(moving_span(cache.per_row, row, ctx.tick));
    }
    let mut add_pixels = |pixels: Option<Range<u32>>| {
        add(pixels.map(|pixels| {
            let start = (pixels.start / 2) as usize;
            let end = (pixels.end.div_ceil(2) as usize).min(cache.per_row);
            start..end
        }));
    };
    if let Some(overlay) = ctx.overlay {
        add_pixels(if cache.overlay_baked {
            overlay.changing_span(row, cache.width, cache.height)
        } else {
            overlay.plate_span(row, cache.width, cache.height)
        });
    }
    if let Some(ident) = ctx.ident {
        add_pixels(ident.plate_span(row, cache.width, cache.height));
    }
    span
}

/// Restore `span` of `groups` to the pattern's own content for
/// `source_row`, wiping whatever the previous frame drew there.
///
/// `source_row` is a row of the *pattern*, which for a scrolling one is
/// not the row of the frame it ends up on — see
/// [`FrameCache::source_row`]. It is only for patterns whose content
/// varies down the frame; the single-template ones ignore it.
fn copy_template(
    pattern: &Pattern,
    groups: &mut [PixelGroup],
    source_row: u32,
    per_row: usize,
    span: Range<usize>,
) {
    match pattern {
        Pattern::Bars { row: template }
        | Pattern::Solid { row: template }
        | Pattern::Gradient { row: template }
        | Pattern::SyncTest { row: template, .. } => {
            groups[span.clone()].copy_from_slice(&template[span]);
        }
        Pattern::Image { pgroups } | Pattern::Latency { pgroups, .. } => {
            let start = source_row as usize * per_row;
            groups[span.clone()].copy_from_slice(&pgroups[start + span.start..start + span.end]);
        }
        Pattern::Grid {
            line_row,
            field_row,
            pitch,
            thickness,
            ..
        } => {
            let template = if on_grid_line(source_row, *pitch, *thickness) {
                line_row
            } else {
                field_row
            };
            groups[span.clone()].copy_from_slice(&template[span]);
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
    if let Pattern::SyncTest { test, .. } = pattern {
        test.draw_row(groups, row, ctx.tick);
    }
    if let Pattern::Latency { latency, .. } = pattern {
        latency.draw_row(groups, row, ctx.tick);
    }
    if ctx.moving {
        apply_moving_overlay(groups, row, ctx.tick);
    }
    if let Some(overlay) = ctx.overlay {
        overlay.draw(groups, row, width, height, ctx.tick, ctx.elapsed);
    }
    if let Some(ident) = ctx.ident {
        ident.draw(groups, row, width, height, ctx.tick);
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
    let offset = scroll_offset(pattern, ctx.tick, height);

    for row in 0..height {
        // `row + offset` unwrapped, deliberately: `on_grid_line` is
        // periodic, so the grid needs no modulo here, and *not* copying
        // the cache's wrap arithmetic is what makes this an independent
        // answer rather than the same answer twice.
        copy_template(pattern, groups, row + offset, per_row, 0..per_row);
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

    /// A sync-test pattern at the tests' geometry, with the defaults the
    /// command line would have handed it.
    fn sync_pattern(width: u32, height: u32, bounce: bool) -> Pattern {
        let format = st2110_core::audio::AudioFormat::l24_48k_stereo();
        let signal = crate::sync_test::SyncSignal::new(
            &format,
            60,
            crate::sync_test::DEFAULT_PERIOD_MS,
            crate::sync_test::DEFAULT_PER_BAR,
            crate::sync_test::DEFAULT_BLIP_MS,
            crate::sync_test::DEFAULT_FREQ_HZ,
            crate::sync_test::DEFAULT_ACCENT_FREQ_HZ,
            0.5,
        )
        .expect("the defaults are generatable");
        Pattern::sync_test(
            width,
            SyncTest::new(signal, width, height, bounce).expect("a drawable geometry"),
        )
    }

    fn context(tick: u64, moving: bool, overlay: Option<&Overlay>) -> FrameContext<'_> {
        FrameContext {
            tick,
            elapsed: Duration::from_millis(tick * 16),
            moving,
            overlay,
            ident: None,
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
        let mut cache = FrameCache::with_overlay(pattern, width, height, overlay);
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
            ("grid", Pattern::grid(640, 64, 2)),
            ("grid-still", Pattern::grid(640, 64, 0)),
            ("grid-upwards", Pattern::grid(640, 64, -3)),
            // The sync test is the pattern with the most per-frame
            // content and the only one whose dirty span moves on two
            // axes at once, which makes it the one most able to leave a
            // stale pixel behind. Both forms, because the ball is the
            // half that moves.
            ("sync-test", sync_pattern(640, 360, false)),
            ("sync-test-bounce", sync_pattern(640, 360, true)),
            // LAT-01: the bar is the one element whose span jumps a whole
            // step sideways every frame, and wraps — the frame after the
            // wrap is where a stale bar would be left standing.
            ("latency", latency_pattern(640, 360)),
        ];
        for (name, pattern) in &patterns {
            for overlay in [None, Some(&overlay)] {
                // A cache is built for one overlay (LX-14 bakes its still
                // rows in), and then reused across both motions and every
                // tick: frame N must not inherit anything frame N-1 drew.
                let mut cache = FrameCache::with_overlay(pattern, 640, 360, overlay);
                let mut frame = frame_buffer(640, 360);
                for moving in [false, true] {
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

    fn latency_pattern(width: u32, height: u32) -> Pattern {
        let latency = Latency::new(width, height, 60, 4).expect("a readable geometry");
        Pattern::latency(latency, width, height)
    }

    /// A channel ident at the tests' geometry, with the shape the bench
    /// actually sends: 16 channels, the only carve the converter embeds.
    fn test_channel_ident() -> ChannelIdent {
        let format =
            st2110_core::audio::AudioFormat::new(st2110_core::audio::SampleFormat::L24, 48_000, 16)
                .expect("a legal essence");
        let ident = crate::ident::Ident::new(&format, crate::tone::DEFAULT_FREQ_HZ, 0.5)
            .expect("a legal ident");
        ChannelIdent::new(ident, format.sample_rate, 60)
    }

    /// The cache's contract again, with the blinking numeral on: it is
    /// the one element that changes a large block of pixels in the
    /// *middle* of the frame, so a span it under-declared would leave a
    /// stale numeral — the wrong channel number — on the picture an
    /// operator is reading the channel map off.
    ///
    /// `moving` on as well, because the band crosses the plate and makes
    /// the rows where two elements' spans have to be unioned.
    #[test]
    fn a_cached_frame_with_the_channel_numeral_is_byte_identical_too() {
        let overlay = test_overlay();
        let visual = test_channel_ident();
        let patterns = [
            ("bars", Pattern::bars(100, 640)),
            ("grid", Pattern::grid(640, 64, 2)),
        ];
        for (name, pattern) in &patterns {
            let mut cache = FrameCache::with_overlay(pattern, 640, 360, Some(&overlay));
            let mut frame = frame_buffer(640, 360);
            // Across a blink: at 60 fps half a 300 ms beat is 9 frames,
            // so these ticks straddle the numeral lighting and going
            // dark, which is where a stale pixel would show.
            for tick in 0..24u64 {
                let ctx = FrameContext {
                    tick,
                    elapsed: Duration::from_millis(tick * 16),
                    moving: true,
                    overlay: Some(&overlay),
                    ident: Some(&visual),
                };
                render_frame(pattern, &mut frame, &ctx, &mut cache);

                let mut reference = frame_buffer(640, 360);
                let mut groups = Vec::new();
                render_frame_uncached(pattern, &mut reference, 640, 360, &ctx, &mut groups);
                assert_eq!(
                    frame, reference,
                    "{name}: cached frame differs at tick {tick}"
                );
            }
        }
    }

    /// The numeral actually reaches the wire, and it changes when the
    /// blink does — the end-to-end check that the overlay is not being
    /// drawn and then overwritten by the pattern under it.
    #[test]
    fn the_numeral_blinking_changes_the_frame_that_goes_out() {
        let visual = test_channel_ident();
        let pattern = Pattern::bars(100, 640);
        let mut cache = FrameCache::new(&pattern, 640, 360);
        let mut frames = Vec::new();
        for tick in 0..24u64 {
            let mut frame = frame_buffer(640, 360);
            let ctx = FrameContext {
                tick,
                elapsed: Duration::from_millis(tick * 16),
                moving: false,
                overlay: None,
                ident: Some(&visual),
            };
            render_frame(&pattern, &mut frame, &ctx, &mut cache);
            frames.push(frame);
        }
        let bare = render(&pattern, 640, 360, 0, false);
        assert!(
            frames.iter().any(|frame| *frame != bare),
            "the numeral never changed the picture"
        );
        assert!(
            frames.windows(2).any(|pair| pair[0] != pair[1]),
            "the numeral never blinked across 24 frames"
        );
    }

    /// The same, at the geometry the sender actually runs and with the
    /// overlay in the corner the default puts it in.
    #[test]
    fn the_cache_is_exact_at_1080p_too() {
        let overlay = test_overlay();
        let pattern = Pattern::bars(100, 1920);
        let mut cache = FrameCache::with_overlay(&pattern, 1920, 1080, Some(&overlay));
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

    /// LX-14's baked plate, in every corner: across enough frames that the
    /// sweep goes all the way round and the clock's millisecond digits all
    /// change, one reused cache stays byte-identical to the uncached
    /// renderer — with and without the moving band crossing the plate.
    #[test]
    fn a_baked_overlay_is_exact_in_every_corner() {
        use crate::overlay::OverlayPosition::*;
        let pattern = Pattern::bars(100, 1280);
        for position in [TopLeft, TopRight, BottomLeft, BottomRight] {
            let overlay = Overlay::new(
                position,
                ["NAME".into(), "HOST".into(), "TO".into(), "FORMAT".into()],
            );
            let mut cache = FrameCache::with_overlay(&pattern, 1280, 720, Some(&overlay));
            let mut frame = frame_buffer(1280, 720);
            for tick in 0..20u64 {
                let moving = tick % 3 == 0;
                let ctx = FrameContext {
                    tick,
                    elapsed: Duration::from_millis(tick * 1_037),
                    moving,
                    overlay: Some(&overlay),
                    ident: None,
                };
                render_frame(&pattern, &mut frame, &ctx, &mut cache);
                let mut reference = frame_buffer(1280, 720);
                let mut groups = Vec::new();
                render_frame_uncached(&pattern, &mut reference, 1280, 720, &ctx, &mut groups);
                assert_eq!(frame, reference, "{position:?}: tick {tick}");
            }
        }
    }

    /// What LX-14 bought: at 1080p a frame redraws the plate's clock line
    /// and sweep, 40 rows, not its 216. The count is pinned so a change to
    /// the plate's layout has to say what it costs.
    #[test]
    fn a_frame_redraws_only_the_plates_changing_rows() {
        let overlay = test_overlay();
        let plate = (0..1080)
            .filter(|&row| overlay.plate_span(row, 1920, 1080).is_some())
            .count();
        let changing = (0..1080)
            .filter(|&row| overlay.changing_span(row, 1920, 1080).is_some())
            .count();
        assert_eq!((plate, changing), (216, 40));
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
            // G-03's brief asks for the identity plate to still work over
            // the sync graphic; the plate is in a corner and the circles
            // are two thirds down, so the two do not fight, but "they do
            // not fight" is worth an assertion rather than a hope.
            sync_pattern(1920, 1080, true),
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

    // ------------------------------------------------------------ the grid

    const GRID_W: u32 = 640;
    const GRID_H: u32 = 360;
    const GRID_PITCH: u32 = 64;

    fn row_of(frame: &[u8], row: u32, width: u32) -> Vec<PixelGroup> {
        let per_row = (width / 2) as usize;
        let row_bytes = per_row * pgroup::PGROUP_BYTES;
        let mut groups = vec![PixelGroup::default(); per_row];
        let at = row as usize * row_bytes;
        pgroup::unpack(&frame[at..at + row_bytes], &mut groups).unwrap();
        groups
    }

    /// The thing the whole cache redesign exists to get right: frame N+1
    /// is frame N moved up by exactly `--scroll` rows, with the rows that
    /// scrolled off the top replaced by ones that are *also* correct grid
    /// — no seam, no duplicated line, no dropped one.
    #[test]
    fn the_grid_scrolls_by_exactly_the_rows_asked_for() {
        for scroll in [1i32, 2, 7, -2] {
            let pattern = Pattern::grid(GRID_W, GRID_PITCH, scroll);
            let mut cache = FrameCache::new(&pattern, GRID_W, GRID_H);
            let mut previous = frame_buffer(GRID_W, GRID_H);
            render_frame(
                &pattern,
                &mut previous,
                &context(0, false, None),
                &mut cache,
            );
            let mut frame = frame_buffer(GRID_W, GRID_H);
            render_frame(&pattern, &mut frame, &context(1, false, None), &mut cache);

            let row_bytes = previous.len() / GRID_H as usize;
            let shift = scroll.unsigned_abs() as usize;
            let kept = GRID_H as usize - shift;
            // A downward scroll moves the picture down the screen, so the
            // rows frame 1 keeps are frame 0's, found `shift` rows higher
            // up; a negative scroll is the same statement mirrored.
            let (from, to) = if scroll > 0 {
                (&previous[..kept * row_bytes], &frame[shift * row_bytes..])
            } else {
                (&previous[shift * row_bytes..], &frame[..kept * row_bytes])
            };
            assert_eq!(from, to, "--scroll {scroll} did not move by {shift} rows");
        }
    }

    /// The seam the base buffer's "whole number of periods" sizing exists
    /// to prevent: at 360 rows with a 64-pixel pitch the buffer is 512
    /// rows, so the window runs off its end from tick 77 onwards, and the
    /// wrap has to be invisible. Held against the uncached renderer,
    /// which does no wrapping at all.
    #[test]
    fn the_window_wrapping_the_end_of_the_buffer_leaves_no_seam() {
        let pattern = Pattern::grid(GRID_W, GRID_PITCH, 2);
        let mut cache = FrameCache::new(&pattern, GRID_W, GRID_H);
        let mut frame = frame_buffer(GRID_W, GRID_H);
        // 256 ticks at 2 rows each is a full trip round the 512-row
        // buffer, wrap included.
        for tick in (0..258u64).step_by(3) {
            let ctx = context(tick, false, None);
            render_frame(&pattern, &mut frame, &ctx, &mut cache);
            assert_eq!(
                frame,
                render_uncached(&pattern, GRID_W, GRID_H, tick, false, None),
                "tick {tick}"
            );
        }
    }

    /// A full period later the picture is the one we started with — the
    /// grid repeats where it says it does, which is what makes the wrap
    /// above legitimate rather than merely unnoticed.
    #[test]
    fn the_grid_comes_back_to_itself_after_one_period() {
        let pattern = Pattern::grid(GRID_W, GRID_PITCH, 2);
        let mut cache = FrameCache::new(&pattern, GRID_W, GRID_H);
        let mut first = frame_buffer(GRID_W, GRID_H);
        render_frame(&pattern, &mut first, &context(0, false, None), &mut cache);
        let period = GRID_PITCH * super::GRID_MAJOR_EVERY;
        let mut later = frame_buffer(GRID_W, GRID_H);
        render_frame(
            &pattern,
            &mut later,
            &context(u64::from(period / 2), false, None),
            &mut cache,
        );
        assert_eq!(first, later, "a period of scrolling should close the loop");
    }

    /// `--scroll 0` is a legal request for a still grid, and must not be
    /// answered with a slowly creeping one.
    #[test]
    fn a_grid_that_does_not_scroll_holds_still() {
        let pattern = Pattern::grid(GRID_W, GRID_PITCH, 0);
        let mut cache = FrameCache::new(&pattern, GRID_W, GRID_H);
        let mut first = frame_buffer(GRID_W, GRID_H);
        render_frame(&pattern, &mut first, &context(0, false, None), &mut cache);
        for tick in [1u64, 99, 100_000] {
            let mut frame = frame_buffer(GRID_W, GRID_H);
            render_frame(
                &pattern,
                &mut frame,
                &context(tick, false, None),
                &mut cache,
            );
            assert_eq!(first, frame, "tick {tick} moved a still grid");
        }
    }

    /// Lines where the pitch says, and every fourth one twice as thick.
    #[test]
    fn the_lines_land_where_the_pitch_says() {
        let pattern = Pattern::grid(GRID_W, GRID_PITCH, 0);
        let frame = render(&pattern, GRID_W, GRID_H, 0, false);
        let white = st2110_core::convert::LUMA_WHITE;
        let black = st2110_core::convert::LUMA_BLACK;
        let thickness = super::grid_thickness(GRID_PITCH);

        // Row 0 is a major horizontal line: solid across the frame.
        for group in row_of(&frame, 0, GRID_W) {
            assert_eq!((group.y0, group.y1), (white, white), "row 0 is a line");
        }
        // ...and it is twice as thick as the minor line at `pitch`.
        for row in [2 * thickness - 1, GRID_PITCH + thickness - 1] {
            assert_eq!(row_of(&frame, row, GRID_W)[9].y0, white, "row {row}");
        }
        for row in [2 * thickness, GRID_PITCH + thickness] {
            assert_eq!(row_of(&frame, row, GRID_W)[9].y0, black, "row {row}");
        }

        // A row between horizontal lines is dark field with the vertical
        // lines standing in it, on the same spacing.
        let field = row_of(&frame, GRID_PITCH / 2, GRID_W);
        assert_eq!(field[0].y0, white, "the major vertical line at x=0");
        assert_eq!(field[9].y0, black, "the field between vertical lines");
        let at_pitch = (GRID_PITCH / 2) as usize;
        assert_eq!(field[at_pitch].y0, white, "the vertical line at the pitch");
    }

    /// A pitch smaller than the frame's own scale must not panic or
    /// produce a buffer the renderer then indexes off the end of.
    #[test]
    fn a_frame_shorter_than_the_grids_period_still_renders() {
        let pattern = Pattern::grid(64, 64, 3);
        let mut cache = FrameCache::new(&pattern, 64, 16);
        let mut frame = frame_buffer(64, 16);
        for tick in 0..8u64 {
            render_frame(
                &pattern,
                &mut frame,
                &context(tick, false, None),
                &mut cache,
            );
        }
    }

    /// G-01's cost claim, measured rather than asserted from the shape of
    /// the code: composing a scrolling frame is copies, so it should land
    /// in the same order of magnitude as a static pattern's single copy.
    ///
    /// Ignored because it is a measurement — a loaded machine makes it a
    /// flaky test and nothing else. Run it deliberately, and in release:
    ///
    /// ```text
    /// cargo test -p lunalux-pattern --release render_cost -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "a per-frame cost measurement, not a correctness test; run it                 explicitly and in --release"]
    fn render_cost_of_a_scrolling_grid_is_the_order_of_a_static_one() {
        use std::time::Instant;
        const W: u32 = 1920;
        const H: u32 = 1080;
        const FRAMES: u64 = 300;

        let overlay = test_overlay();
        let latency = || Pattern::latency(Latency::new(W, H, 60, 30).expect("readable"), W, H);
        let cases: [(&str, Pattern, bool); 7] = [
            ("bars", Pattern::bars(100, W), false),
            ("bars+overlay", Pattern::bars(100, W), true),
            ("grid still", Pattern::grid(W, 64, 0), false),
            ("grid scroll 2", Pattern::grid(W, 64, 2), false),
            ("grid scroll 2+overlay", Pattern::grid(W, 64, 2), true),
            // P-09: its counter, painted a pixel at a time, was most of
            // this slot on the-brain.
            ("latency", latency(), false),
            ("latency+overlay", latency(), true),
        ];
        // One frame slot at 1080p60, the budget the brief says generation
        // must not miss.
        let slot_us = 1_000_000.0 / 60.0;
        for (name, pattern, with_overlay) in &cases {
            let mut cache = FrameCache::new(pattern, W, H);
            let mut frame = frame_buffer(W, H);
            let overlay = with_overlay.then_some(&overlay);
            // Warm the buffers so the first frame's page faults are not
            // counted as the pattern's cost.
            render_frame(pattern, &mut frame, &context(0, false, overlay), &mut cache);
            let start = Instant::now();
            for tick in 0..FRAMES {
                render_frame(
                    pattern,
                    &mut frame,
                    &context(tick, false, overlay),
                    &mut cache,
                );
            }
            let per_frame = start.elapsed().as_secs_f64() * 1e6 / FRAMES as f64;
            println!(
                "{name:>22}: {per_frame:7.1} us/frame  ({:.1}% of a 1080p60 slot)",
                per_frame / slot_us * 100.0
            );
            assert!(
                per_frame < slot_us,
                "{name} costs {per_frame:.1} us, more than a 1080p60 frame slot"
            );
        }
    }
}
