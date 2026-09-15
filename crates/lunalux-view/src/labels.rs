//! Where the wall's words go, and what they look like.
//!
//! MV-02 re-sent the pictures and not the labels: the compositor reads
//! tile *wire bytes* to keep 10 bits end to end, and the window's labels
//! are egui's — RGBA8, in window coordinates, on the other side of a
//! colour conversion this path does not have. So the wall gets its own
//! text, rasterised into the Y/Cb/Cr planes at the wall's raster by the
//! compose shader's `label` entry point.
//!
//! # The window and the wire are allowed to differ
//!
//! They do differ, deliberately, and it is not a bug to file:
//!
//! - The **window** keeps its egui overlay — anti-aliased, styled, laid
//!   out in window coordinates, and free to change with the window's size
//!   because nothing downstream depends on it.
//! - The **wire** carries these glyphs instead: a 5x7 bitmap font burnt
//!   into the planes at the wall's own fixed raster, which is what a
//!   downstream monitor, converter or recorder will see.
//!
//! Same words, two rasterisers, because the two outputs have genuinely
//! different constraints. What must not differ is the *text*, and both
//! read it from the same [`crate::layout::LayoutTile::label`].
//!
//! # This module is the style sheet
//!
//! Everything here between the two rules below is a **product choice** —
//! where a label sits in its tile, how big it is, what an unfed tile says.
//! None of it is forced by the format, the codec or the GPU, and all of it
//! is the sort of thing an operator will eventually have an opinion about.
//! It lives in one place so that opinion costs one edit.

use st2110_core::convert::{LUMA_BLACK, LUMA_WHITE};
use st2110_core::font::{glyph, GLYPH_COLS, GLYPH_ROWS};

// --- product choices -------------------------------------------------

/// Cell pixels per logical glyph pixel: the scale that decides how big a
/// label is. Tied to the cell's *smaller* dimension so a wide, short tile
/// does not get text too tall to fit in it.
///
/// At 180, a 2x2 wall at 1080p (540-tall cells) draws 3x glyphs — 21 px of
/// text — which is legible on a monitor across a gallery and small enough
/// to stay out of the picture's way.
const CELL_PER_GLYPH_PIXEL: u32 = 180;

/// Gap between the tile's edge and the label's plate, in logical pixels.
const INSET: u32 = 2;

/// What an unfed tile says, and how much bigger it is drawn than the
/// tile's own label — this is the line an operator reads from across the
/// room to see that a source is missing.
const NO_SIGNAL_TEXT: &str = "NO SIGNAL";
const NO_SIGNAL_SCALE: u32 = 2;

/// Lit pixels are reference white, the plate behind them legal black.
/// Both are legal 10-bit narrow-range codes: a label is part of the
/// picture now, and a scope downstream will be looking at it.
const TEXT_LUMA: u32 = LUMA_WHITE as u32;

// --- geometry the shader also knows ----------------------------------

/// One blank column between characters. **Must match `CHAR_PITCH` in
/// `compose_wall_ycbcr444_10.wgsl`** — the host sizes the plate with it
/// and the shader lays the characters out with it.
const CHAR_PITCH: u32 = GLYPH_COLS + 1;
/// Blank logical pixels around the text inside its plate. **Must match
/// `PLATE_MARGIN` in the shader**, for the same reason.
const PLATE_MARGIN: u32 = 1;

/// Runs of text one tile can contribute: its label, and its no-signal
/// line. Fixes each run's cache index, so a buffer and its bind group
/// survive from frame to frame.
pub const RUNS_PER_TILE: usize = 2;

/// One run of text to burn into the wall: a tile's label, or the
/// no-signal line of a tile with nothing feeding it.
///
/// Borrowed for the duration of a `compose::WallCompositor` call — the
/// text belongs to the layout, and nothing here should own a second copy
/// of it. Not an intra-doc link: that module is Darwin-only and this one
/// is not, so the link would dangle on the other leg.
pub struct LabelRun<'a> {
    /// Cache index, stable per (tile, line): what the compositor keys this
    /// run's glyph buffer and bind groups under.
    pub index: usize,
    /// The words, as the layout spells them. Upper-cased on the way to
    /// the font, which defines no lowercase glyphs.
    pub text: &'a str,
    /// Characters actually drawn — fewer than `text` has when the tile is
    /// too narrow for all of them.
    pub chars: u32,
    /// The plate's rectangle in the wall raster, clamped to it.
    pub rect: (u32, u32, u32, u32),
    /// Wall pixels per logical glyph pixel.
    pub scale: u32,
    /// Luma code for lit pixels.
    pub luma: u32,
}

/// The scale a tile of this size draws its label at.
fn scale_for(cell_w: u32, cell_h: u32) -> u32 {
    (cell_w.min(cell_h) / CELL_PER_GLYPH_PIXEL).max(1)
}

/// The plate's size in wall pixels for `chars` characters at `scale`.
///
/// The width is the text's own — `chars * CHAR_PITCH` would count a
/// trailing gap after the last character that nothing draws.
fn plate_size(chars: u32, scale: u32) -> (u32, u32) {
    let text_w = chars * CHAR_PITCH - (CHAR_PITCH - GLYPH_COLS);
    (
        (text_w + 2 * PLATE_MARGIN) * scale,
        (GLYPH_ROWS + 2 * PLATE_MARGIN) * scale,
    )
}

/// How many of `text`'s characters fit in `avail` wall pixels at `scale`.
fn chars_that_fit(text: &str, avail: u32, scale: u32) -> u32 {
    let wanted = text.chars().count() as u32;
    for chars in (1..=wanted).rev() {
        if plate_size(chars, scale).0 <= avail {
            return chars;
        }
    }
    0
}

/// Every run of text one tile contributes, appended to `out`.
///
/// `cell` is the tile's rectangle in the wall raster and `wall` the wall's
/// own size; a run is skipped rather than clipped when the cell has no
/// room for it, because half a word burnt into a picture is worse than
/// none. A tile with a picture contributes its label; a tile with nothing
/// feeding it contributes its label *and* the no-signal line, which is
/// what the window's no-signal card shows in the same place.
pub fn runs_for_tile<'a>(
    tile: usize,
    label: &'a str,
    has_picture: bool,
    cell: (u32, u32, u32, u32),
    wall: (u32, u32),
    out: &mut Vec<LabelRun<'a>>,
) {
    let (cell_x, cell_y, cell_w, cell_h) = cell;
    if cell_w == 0 || cell_h == 0 {
        return;
    }
    let scale = scale_for(cell_w, cell_h);
    let inset = INSET * scale;

    // The label: bottom-left of its own tile, the corner a multiviewer's
    // UMD has always been in.
    let avail = cell_w.saturating_sub(2 * inset);
    let chars = chars_that_fit(label, avail, scale);
    if chars > 0 {
        let (w, h) = plate_size(chars, scale);
        if h + 2 * inset <= cell_h {
            let x = cell_x + inset;
            let y = cell_y + cell_h - inset - h;
            if let Some(rect) = clamp(x, y, w, h, wall) {
                out.push(LabelRun {
                    index: tile * RUNS_PER_TILE,
                    text: label,
                    chars,
                    rect,
                    scale,
                    luma: TEXT_LUMA,
                });
            }
        }
    }

    if has_picture {
        return;
    }

    // The no-signal line: centred in the tile, bigger, because it is read
    // from further away than a label is.
    //
    // **Never truncated.** A label cut short is still the tile's name and
    // an operator can work out the rest; `NO SIGNAL` cut short is `NO S`,
    // which reads as a bug rather than as a state. So the words drop to
    // whatever scale fits them whole, and a tile too small even at 1x
    // says nothing at all — an empty tile is its own honest answer.
    let chars = NO_SIGNAL_TEXT.chars().count() as u32;
    let Some((scale, w, h)) = (1..=scale * NO_SIGNAL_SCALE).rev().find_map(|scale| {
        let (w, h) = plate_size(chars, scale);
        let fits = w + 2 * INSET * scale <= cell_w && h + 2 * INSET * scale <= cell_h;
        fits.then_some((scale, w, h))
    }) else {
        return;
    };
    let x = cell_x + (cell_w - w) / 2;
    let y = cell_y + (cell_h - h) / 2;
    if let Some(rect) = clamp(x, y, w, h, wall) {
        out.push(LabelRun {
            index: tile * RUNS_PER_TILE + 1,
            text: NO_SIGNAL_TEXT,
            chars,
            rect,
            scale,
            luma: TEXT_LUMA,
        });
    }
}

/// A rectangle trimmed to the wall, or `None` if nothing of it is inside.
///
/// The shader writes every pixel its dispatch covers, so a rectangle that
/// ran off the raster would be a store outside the plane rather than a
/// label with its end cut off. The host is where that is decided.
fn clamp(x: u32, y: u32, w: u32, h: u32, wall: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
    let (wall_w, wall_h) = wall;
    if x >= wall_w || y >= wall_h {
        return None;
    }
    let w = w.min(wall_w - x);
    let h = h.min(wall_h - y);
    (w > 0 && h > 0).then_some((x, y, w, h))
}

/// This run's glyph rows, packed as the shader indexes them: entry
/// `c * GLYPH_ROWS + r` is row `r` of character `c`.
///
/// Writes into `out` rather than returning a `Vec` because a label's rows
/// are rebuilt only when its text changes, and the buffer they are built
/// into is the compositor's, kept across frames.
pub fn pack_glyph_rows(text: &str, chars: u32, out: &mut Vec<u32>) {
    out.clear();
    for ch in text.chars().take(chars as usize) {
        for row in glyph(ch.to_ascii_uppercase()) {
            out.push(u32::from(row));
        }
    }
}

/// The plate's background luma, for a test that wants to say what a label
/// is drawn *on* without reaching into the shader.
pub const fn plate_luma() -> u32 {
    LUMA_BLACK as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const WALL: (u32, u32) = (1920, 1080);

    fn runs(label: &str, has_picture: bool, cell: (u32, u32, u32, u32)) -> Vec<LabelRun<'_>> {
        let mut out = Vec::new();
        runs_for_tile(0, label, has_picture, cell, WALL, &mut out);
        out
    }

    #[test]
    fn a_fed_tile_gets_one_run_in_its_own_bottom_left_corner() {
        let cell = (960, 540, 960, 540);
        let out = runs("PGM", true, cell);
        assert_eq!(out.len(), 1);
        let run = &out[0];
        assert_eq!(run.index, 0);
        assert_eq!(run.chars, 3);
        let (x, y, w, h) = run.rect;
        assert!(
            x > cell.0 && x < cell.0 + cell.2,
            "inside the cell's x span"
        );
        assert!(y + h <= cell.1 + cell.3, "above the cell's bottom edge");
        assert!(y > cell.1 + cell.3 / 2, "in the bottom half");
        assert!(w > 0);
    }

    #[test]
    fn an_unfed_tile_says_so_as_well_as_naming_itself() {
        let out = runs("CAM 4", false, (0, 0, 960, 540));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].text, "CAM 4");
        assert_eq!(out[1].text, NO_SIGNAL_TEXT);
        assert_eq!(out[1].index, 1);
        assert!(
            out[1].scale > out[0].scale,
            "the no-signal line is drawn bigger than the label"
        );
    }

    #[test]
    fn a_label_too_long_for_its_tile_is_shortened_rather_than_overflowing() {
        let cell = (0, 0, 160, 120);
        let out = runs("A VERY LONG TILE NAME INDEED", true, cell);
        let run = &out[0];
        assert!(run.chars < 28, "truncated to {}", run.chars);
        assert!(run.chars > 0);
        assert!(run.rect.0 + run.rect.2 <= cell.2, "stays inside the cell");
    }

    /// `NO S` reads as a bug; `NO SIGNAL` smaller reads as a state.
    #[test]
    fn the_no_signal_line_shrinks_rather_than_truncating() {
        let wanted = NO_SIGNAL_TEXT.chars().count() as u32;
        // Wide enough for the words at 1x and nowhere near 2x.
        let out = runs("CAM", false, (0, 0, 70, 40));
        let no_signal = out
            .iter()
            .find(|run| run.text == NO_SIGNAL_TEXT)
            .expect("an unfed tile says so");
        assert_eq!(
            no_signal.chars, wanted,
            "the no-signal line was cut to {} of {wanted} characters",
            no_signal.chars
        );
    }

    /// And when even 1x will not fit, it says nothing rather than
    /// something misleading.
    #[test]
    fn a_tile_too_small_for_the_whole_no_signal_line_omits_it() {
        let out = runs("C", false, (0, 0, 40, 30));
        assert!(
            out.iter().all(|run| run.text != NO_SIGNAL_TEXT),
            "a tile too narrow for the words drew some of them anyway"
        );
    }

    #[test]
    fn a_tile_with_no_room_for_text_gets_none() {
        assert!(runs("PGM", true, (0, 0, 8, 4)).is_empty());
    }

    #[test]
    fn a_run_never_leaves_the_wall() {
        // A cell hanging off the right edge: the layout allows it, the
        // planes do not.
        let mut out = Vec::new();
        runs_for_tile(0, "EDGE", true, (1800, 900, 400, 300), WALL, &mut out);
        for run in &out {
            let (x, y, w, h) = run.rect;
            assert!(x + w <= WALL.0 && y + h <= WALL.1, "{:?}", run.rect);
        }
    }

    #[test]
    fn glyph_rows_are_packed_as_the_shader_indexes_them() {
        let mut rows = Vec::new();
        pack_glyph_rows("ab", 2, &mut rows);
        assert_eq!(rows.len(), 2 * GLYPH_ROWS as usize);
        // Lowercase reaches the font upper-cased, or every glyph would be
        // a gap.
        assert_eq!(rows[0], u32::from(glyph('A')[0]));
        assert_eq!(rows[GLYPH_ROWS as usize], u32::from(glyph('B')[0]));
        assert!(rows.iter().any(|&bits| bits != 0));
    }

    #[test]
    fn packing_honours_the_truncation_the_geometry_decided() {
        let mut rows = Vec::new();
        pack_glyph_rows("LONG NAME", 4, &mut rows);
        assert_eq!(rows.len(), 4 * GLYPH_ROWS as usize);
    }

    /// The plate is sized for what the shader draws: the last character
    /// has no gap after it.
    #[test]
    fn the_plate_hugs_the_text() {
        let (w, _) = plate_size(1, 1);
        assert_eq!(w, GLYPH_COLS + 2 * PLATE_MARGIN);
        let (w2, _) = plate_size(2, 1);
        assert_eq!(w2, GLYPH_COLS * 2 + 1 + 2 * PLATE_MARGIN);
    }
}
