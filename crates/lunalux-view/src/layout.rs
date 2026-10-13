//! Where each stream's picture lands in the window.
//!
//! A [`Layout`] is an ordered list of named tiles. The window is divided
//! by it and nothing else: the render pass walks the tiles in order, asks
//! each one for its rectangle in the current window, and letterboxes that
//! stream's picture inside it. Invariant 4 of `goals/app-family.md` — "windows
//! are composition surfaces" — is this module and the six lines of
//! [`crate::render`] that call it.
//!
//! # Two kinds of placement, on purpose
//!
//! A preset grid divides the window with **integer arithmetic**: each
//! cell's edges come from the window's own dimensions, so rounding never
//! leaves a seam of unpainted pixels or overruns the last column. That is
//! how the viewer has always drawn its grid and it is not worth losing.
//!
//! A custom layout cannot work that way, because its edges are fractions
//! somebody typed. Those are rounded to whole pixels, which gives the same
//! guarantee for the case that matters: two tiles that share an edge share
//! the *number* on that edge, so they round identically and meet exactly.
//! Tiles that do not share an edge are free to leave a gap, because a
//! layout that asks for a gap should get one.
//!
//! # The file
//!
//! Custom layouts are an **instance** setting (ADR 0017): they belong to
//! the app that opened the window, not to the machine, so they live in a
//! file the operator names rather than in `lunalux-config`. The format is
//! [`Layout::parse`]'s, and it is small on purpose — a person writes one
//! of these in a text editor, and they will.
//!
//! ```text
//! # a large tile with three small ones down the right
//! name Studio A
//!
//! tile 0     0     0.75  1      pgm    Programme
//! tile 0.75  0     0.25  0.3333 cam1   Camera 1
//! tile 0.75  0.3333 0.25 0.3333 cam2   Camera 2
//! tile 0.75  0.6666 0.25 0.3334 cam3   Camera 3
//! ```
//!
//! # A difference tile (MV-12, MV-32)
//!
//! `diff <x> <y> <w> <h> <key> [label]` is a tile that shows the
//! difference of two pictures, mid-grey where they are the same (see
//! `difference.rs`). It has two inputs of its own, **A** and **B**, and
//! shows `A − B`. Each is a place a stream can be put, like a tile, but
//! neither is drawn: only their difference is. On a wall, each is a
//! receiver a controller routes to.
//!
//! ```text
//! tile 0   0 0.5 1 pgm   Programme
//! diff 0.5 0 0.5 1 check Raw − PyroWave
//! ```
//!
//! MV-12's form named two other tiles, `diff … <key> <a> <b> [label]`.
//! A file written then still reads: when the two words after the key are
//! keys of tiles in the same file, they are dropped, and the difference
//! tile has inputs of its own like any other.
//!
//! # Key and label are different things
//!
//! Each tile has a **key** — one word, the fifth field — and a **label**,
//! which is the rest of the line and defaults to the key. The key is what
//! the machine's NMOS node remembers a tile by, so it is what makes a
//! saved route survive a restart (M6-08's rule: identity persists per
//! name, and a *new* name is a new destination). The label is the human
//! name, and renaming it moves the label without moving the UUID — which
//! is ADR 0022's ratified split, and N-03's rename semantics, applied to a
//! tile instead of to an OBS source.
//!
//! So: rename the **label** freely, and a controller's route to that tile
//! still lands. Change the **key** and you have made a different tile, and
//! the layout file says so by construction.

use std::fmt;
use std::path::Path;

/// The most tiles a layout file may name.
///
/// A typo guard rather than a rendering limit — it covers an 8x8 wall,
/// which is well past what any machine in this project can decode (MV-01
/// measured the envelope near three 1080p60 on 10G uncompressed). The
/// ceiling that actually binds is bandwidth, and it is measured, not
/// declared here.
pub const MAX_TILES: usize = 64;

/// How far outside 0..1 a rectangle may stray before it is refused.
///
/// Thirds are the commonest thing a person writes by hand, and
/// `0.3333 * 3` is not 1. Half a pixel on a 4K window is ~0.00013, so this
/// tolerance cannot move a visible edge; it only stops the parser from
/// rejecting arithmetic a human did correctly.
const SLOP: f32 = 0.001;

/// A rectangle of the window, in fractions of it: `0,0` is the top-left
/// corner and `1,1` the bottom-right.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FracRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// One named place in a layout.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutTile {
    key: String,
    label: String,
    rect: FracRect,
    /// A difference tile (MV-32): it shows its two inputs' difference,
    /// `A − B`, and no stream is drawn in it.
    difference: bool,
}

/// One of a difference tile's two inputs (MV-32). The tile shows `A − B`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    A,
    B,
}

impl Side {
    /// Both, in the order they are subtracted.
    pub const BOTH: [Side; 2] = [Side::A, Side::B];

    /// What the side is called on screen and to a controller: `A`, `B`.
    pub fn letter(self) -> &'static str {
        match self {
            Side::A => "A",
            Side::B => "B",
        }
    }

    /// What it is called in a key: `a`, `b`.
    pub fn key(self) -> &'static str {
        match self {
            Side::A => "a",
            Side::B => "b",
        }
    }

    /// The side a key's last part names, either case.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "a" | "A" => Some(Side::A),
            "b" | "B" => Some(Side::B),
            _ => None,
        }
    }
}

impl LayoutTile {
    /// What the machine's node remembers this tile by. Stable across
    /// relabelling; changing it makes a different tile.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The human name — what is written on the tile and advertised as the
    /// receiver's label.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Where it sits, in fractions of the window.
    pub fn rect(&self) -> FracRect {
        self.rect
    }

    /// Whether this is a difference tile (MV-32): it shows its inputs A
    /// and B subtracted, and no stream draws in it.
    pub fn is_difference(&self) -> bool {
        self.difference
    }
}

/// How a layout divides the window.
#[derive(Debug, Clone, PartialEq)]
enum Placement {
    /// A uniform `columns` x `rows` grid, divided by integer arithmetic.
    Grid { columns: u32, rows: u32 },
    /// Rectangles somebody wrote down, rounded to whole pixels.
    Free,
}

/// An ordered list of named tiles that divides one window.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    name: Option<String>,
    tiles: Vec<LayoutTile>,
    placement: Placement,
}

impl Layout {
    /// The layout a window of `count` streams gets when nobody asked for
    /// one: the smallest square-ish grid that holds them, which is what
    /// the viewer has always drawn (M4-14).
    pub fn grid(count: usize) -> Self {
        let (columns, rows) = crate::app::grid(count);
        Self::uniform(None, columns, rows, count.max(1))
    }

    /// A named grid preset: `2x2`, `3x3`, `4x4`, or `1+5` — one large tile
    /// with five small ones around it, the arrangement a broadcast
    /// multiviewer opens with — or `latency-pair`, two tiles side by side
    /// for reading a compressed path's delay (LAT-01), or `difference`,
    /// one difference tile (MV-32).
    ///
    /// Returns `None` for a name this does not know, so the caller can say
    /// what it does know rather than guess.
    pub fn preset(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "2x2" => Some(Self::uniform(Some("2x2"), 2, 2, 4)),
            "3x3" => Some(Self::uniform(Some("3x3"), 3, 3, 9)),
            "4x4" => Some(Self::uniform(Some("4x4"), 4, 4, 16)),
            "1+5" => Some(Self::one_plus_five()),
            "latency-pair" => Some(Self::latency_pair()),
            "difference" => Some(Self::difference()),
            _ => None,
        }
    }

    /// Every preset name, in the order a `--help` should list them.
    pub fn preset_names() -> &'static [&'static str] {
        &["2x2", "3x3", "4x4", "1+5", "latency-pair", "difference"]
    }

    /// `count` tiles of a `columns` x `rows` grid, keyed `1`..`count` in
    /// reading order.
    ///
    /// The keys are numbers because a preset genuinely does not know what
    /// is going to be in each tile; a layout with opinions about that is a
    /// file, and writing one is how an operator says `PGM` instead of `1`.
    fn uniform(name: Option<&str>, columns: u32, rows: u32, count: usize) -> Self {
        let (fw, fh) = (1.0 / columns as f32, 1.0 / rows as f32);
        let tiles = (0..count)
            .map(|index| {
                let column = index as u32 % columns;
                let row = (index as u32 / columns).min(rows.saturating_sub(1));
                LayoutTile {
                    key: (index + 1).to_string(),
                    label: format!("Tile {}", index + 1),
                    rect: FracRect {
                        x: column as f32 * fw,
                        y: row as f32 * fh,
                        w: fw,
                        h: fh,
                    },
                    difference: false,
                }
            })
            .collect();
        Self {
            name: name.map(str::to_string),
            tiles,
            placement: Placement::Grid { columns, rows },
        }
    }

    /// One large tile over the top-left two thirds, three down the right
    /// edge and two along the bottom.
    fn one_plus_five() -> Self {
        let t = 1.0 / 3.0;
        let rects = [
            (0.0, 0.0, 2.0 * t, 2.0 * t),
            (2.0 * t, 0.0, t, t),
            (2.0 * t, t, t, t),
            (2.0 * t, 2.0 * t, t, t),
            (0.0, 2.0 * t, t, t),
            (t, 2.0 * t, t, t),
        ];
        let tiles = rects
            .iter()
            .enumerate()
            .map(|(index, &(x, y, w, h))| LayoutTile {
                key: (index + 1).to_string(),
                label: if index == 0 {
                    "Main".to_string()
                } else {
                    format!("Tile {}", index + 1)
                },
                rect: FracRect { x, y, w, h },
                difference: false,
            })
            .collect();
        Self {
            name: Some("1+5".to_string()),
            tiles,
            placement: Placement::Free,
        }
    }

    /// Two tiles side by side: the uncompressed stream on the left, the
    /// compressed one on the right (LAT-01).
    ///
    /// Made for `lunalux-pattern latency --codec`, which sends the same
    /// frames both ways: with both tiles the same size and on one row, the
    /// offset between their counters and bars is the compressed path's
    /// delay, read straight across. The tiles are keyed `raw` and `coded`
    /// so a command line can say which stream goes where (`--tile
    /// raw=a.sdp --tile coded=b.sdp`) rather than trust the order.
    ///
    /// The tiles are the window's full height, so each 16:9 picture is
    /// letterboxed and its UMD sits in the black bar beneath it rather
    /// than over the pattern's ruler and frame strip (MV-12's finding).
    /// MV-12 put the pair's difference beneath them; MV-32 took it out on
    /// the owner's word — "the grey wouldn't really help with latency" —
    /// and the difference is a tile of its own ([`Self::difference`]).
    fn latency_pair() -> Self {
        let pair = |x: f32| FracRect {
            x,
            y: 0.0,
            w: 0.5,
            h: 1.0,
        };
        let tiles = vec![
            LayoutTile {
                key: "raw".to_string(),
                label: "Uncompressed (2110-20)".to_string(),
                rect: pair(0.0),
                difference: false,
            },
            LayoutTile {
                key: "coded".to_string(),
                label: "Compressed (2110-22)".to_string(),
                rect: pair(0.5),
                difference: false,
            },
        ];
        Self {
            name: Some("latency-pair".to_string()),
            tiles,
            placement: Placement::Free,
        }
    }

    /// One difference tile filling the window, keyed `diff` (MV-32): two
    /// streams routed to its A and B, and their difference.
    fn difference() -> Self {
        Self {
            name: Some("difference".to_string()),
            tiles: vec![LayoutTile {
                key: "diff".to_string(),
                label: "Difference".to_string(),
                rect: FracRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0,
                },
                difference: true,
            }],
            placement: Placement::Free,
        }
    }

    /// The layout's own name, when it has one.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn tiles(&self) -> &[LayoutTile] {
        &self.tiles
    }

    pub fn len(&self) -> usize {
        self.tiles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    /// The tile with this key, and where it sits in the order.
    pub fn index_of(&self, key: &str) -> Option<usize> {
        self.tiles.iter().position(|tile| tile.key == key)
    }

    /// How many places a stream can be put in (MV-32), counting the ones
    /// nothing can be: one per tile, and then two more — A and B — per
    /// difference tile.
    ///
    /// Place `i` below [`len`](Self::len) is tile `i`; a difference
    /// tile's own place is never filled. After the tiles come each
    /// difference tile's A and B, in layout order. The numbering is only
    /// ever used within one layout: across a change of layout, a place is
    /// known by its tile's key and side.
    pub fn place_count(&self) -> usize {
        self.tiles.len() + 2 * self.tiles.iter().filter(|tile| tile.difference).count()
    }

    /// The place of difference tile `tile`'s input `side`, or `None` when
    /// `tile` is not a difference tile.
    pub fn side_place(&self, tile: usize, side: Side) -> Option<usize> {
        if !self.tiles.get(tile)?.difference {
            return None;
        }
        let before = self.tiles[..tile]
            .iter()
            .filter(|tile| tile.difference)
            .count();
        Some(
            self.tiles.len()
                + 2 * before
                + match side {
                    Side::A => 0,
                    Side::B => 1,
                },
        )
    }

    /// What place `place` is: a tile, or one input of a difference tile.
    pub fn place(&self, place: usize) -> Option<(usize, Option<Side>)> {
        if place < self.tiles.len() {
            return Some((place, None));
        }
        let k = place - self.tiles.len();
        let tile = self
            .tiles
            .iter()
            .enumerate()
            .filter(|(_, tile)| tile.difference)
            .nth(k / 2)?
            .0;
        let side = if k.is_multiple_of(2) {
            Side::A
        } else {
            Side::B
        };
        Some((tile, Some(side)))
    }

    /// Whether a stream can be put in place `place`: a tile that is not a
    /// difference tile, or a difference tile's A or B.
    pub fn takes_stream(&self, place: usize) -> bool {
        match self.place(place) {
            Some((tile, None)) => !self.tiles[tile].difference,
            Some((_, Some(_))) => true,
            None => false,
        }
    }

    /// Make one tile a difference tile, or a picture tile again (MV-32: a
    /// tile of a wall switched on its settings page). Its key, label and
    /// place in the window stay. `false` when no tile has that key.
    pub fn set_difference(&mut self, key: &str, difference: bool) -> bool {
        match self.tiles.iter_mut().find(|tile| tile.key == key) {
            Some(tile) => {
                tile.difference = difference;
                true
            }
            None => false,
        }
    }

    /// Call one tile something else, keeping its key — and so its NMOS
    /// identity (MV-10: a tile renamed on the wall's settings page).
    /// `false` when no tile has that key.
    ///
    /// The label is taken as given apart from line breaks and `#`, which
    /// the file format could not carry back: a label that would not
    /// survive [`to_text`](Self::to_text) is not one to hand a wall.
    pub fn relabel(&mut self, key: &str, label: &str) -> bool {
        let clean: String = label
            .chars()
            .filter(|ch| !matches!(ch, '#' | '\n' | '\r'))
            .collect();
        let clean = clean.trim();
        match self.tiles.iter_mut().find(|tile| tile.key == key) {
            Some(tile) if !clean.is_empty() => {
                tile.label = clean.to_string();
                true
            }
            Some(_) => false,
            None => false,
        }
    }

    /// This layout written in the file format [`parse`](Self::parse) reads
    /// (MV-10): what a wall's settings page shows an operator to edit, so
    /// that a preset is a starting point for a custom layout rather than a
    /// dead end.
    ///
    /// Reading it back gives the same keys, labels and rectangles; a grid
    /// comes back as the rectangles it divides into, which place to the
    /// same pixel to within the rounding the format already allows.
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        if let Some(name) = &self.name {
            text.push_str(&format!("name {name}\n"));
        }
        for tile in &self.tiles {
            let rect = tile.rect;
            let keyword = if tile.difference { "diff" } else { "tile" };
            text.push_str(&format!(
                "{keyword} {} {} {} {} {} {}\n",
                fraction(rect.x),
                fraction(rect.y),
                fraction(rect.w),
                fraction(rect.h),
                tile.key,
                tile.label
            ));
        }
        text
    }

    /// The rectangle of a `width` x `height` window that the `index`th
    /// tile gets, in physical pixels.
    ///
    /// An index past the last tile is clamped into the window rather than
    /// walking off it: a layout always has a tile for every stream, but
    /// arithmetic that cannot overrun is cheaper than arithmetic that is
    /// merely never asked to.
    pub fn cell(&self, index: usize, width: u32, height: u32) -> (f32, f32, f32, f32) {
        match self.placement {
            Placement::Grid { columns, rows } => {
                crate::app::cell(index, columns, rows, width, height)
            }
            Placement::Free => {
                let Some(tile) = self.tiles.get(index) else {
                    return (0.0, 0.0, width as f32, height as f32);
                };
                let rect = tile.rect;
                let (w, h) = (width as f32, height as f32);
                // Edges, not origin-plus-size: two tiles that share an edge
                // share its fraction, so they round to the same pixel and
                // meet with no seam and no overlap.
                let left = (rect.x * w).round();
                let top = (rect.y * h).round();
                let right = ((rect.x + rect.w) * w).round().min(w);
                let bottom = ((rect.y + rect.h) * h).round().min(h);
                (left, top, (right - left).max(0.0), (bottom - top).max(0.0))
            }
        }
    }

    /// The size a window showing this layout should open at.
    ///
    /// A grid opens at one cell per tile, capped to something that fits on
    /// a laptop screen — the arithmetic the viewer has always used. A
    /// custom layout has no cell size to multiply out, so it opens at the
    /// cap in 16:9, which is the shape every raster this project carries
    /// is closest to.
    pub fn initial_window_size(&self) -> (u32, u32) {
        match self.placement {
            Placement::Grid { columns, rows } => crate::app::initial_window_size(columns, rows),
            Placement::Free => {
                let (max_w, max_h) = crate::app::MAX_INITIAL_WINDOW;
                let height = (max_w * 9 / 16).min(max_h);
                ((height * 16 / 9).min(max_w).max(1), height.max(1))
            }
        }
    }

    /// Read a layout file.
    ///
    /// The path is named in the error, because "this file is wrong" is
    /// only useful to someone who has several.
    pub fn read(path: &Path) -> Result<Self, LayoutError> {
        let text = std::fs::read_to_string(path).map_err(|e| LayoutError {
            file: Some(path.display().to_string()),
            line: 0,
            message: format!("cannot read it: {e}"),
        })?;
        Self::parse(&text).map_err(|e| LayoutError {
            file: Some(path.display().to_string()),
            ..e
        })
    }

    /// Parse the layout format described in this module's docs.
    ///
    /// Every refusal names the line and says what was expected, because
    /// the file is hand-written and a blank window is the worst possible
    /// way to be told about a typo.
    pub fn parse(text: &str) -> Result<Self, LayoutError> {
        let mut name: Option<String> = None;
        let mut tiles: Vec<LayoutTile> = Vec::new();

        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            let content = match raw.split_once('#') {
                Some((before, _)) => before.trim(),
                None => raw.trim(),
            };
            if content.is_empty() {
                continue;
            }
            let (keyword, rest) = match content.split_once(char::is_whitespace) {
                Some((keyword, rest)) => (keyword, rest.trim()),
                None => (content, ""),
            };
            match keyword {
                "name" => {
                    if rest.is_empty() {
                        return Err(LayoutError::at(line, "`name` needs a name after it"));
                    }
                    if name.is_some() {
                        return Err(LayoutError::at(
                            line,
                            "a second `name` line; there is one layout in a file",
                        ));
                    }
                    name = Some(rest.to_string());
                }
                "tile" | "diff" => {
                    let tile = parse_tile(line, rest, keyword == "diff")?;
                    if tiles.iter().any(|existing| existing.key == tile.key) {
                        return Err(LayoutError::at(
                            line,
                            format!(
                                "a second tile keyed `{}`; keys are what a controller routes to, \
                                 so they have to be different",
                                tile.key
                            ),
                        ));
                    }
                    if tiles.len() == MAX_TILES {
                        return Err(LayoutError::at(
                            line,
                            format!(
                                "more than {MAX_TILES} tiles; that is past anything this can draw"
                            ),
                        ));
                    }
                    tiles.push(tile);
                }
                other => {
                    return Err(LayoutError::at(
                        line,
                        format!(
                            "`{other}` is not something a layout file says; expected `tile`, \
                             `diff` or `name`"
                        ),
                    ));
                }
            }
        }

        if tiles.is_empty() {
            return Err(LayoutError::at(
                0,
                "no tiles: a layout needs at least one `tile x y w h key [label]` line",
            ));
        }
        drop_mv12_pairs(&mut tiles);
        Ok(Self {
            name,
            tiles,
            placement: Placement::Free,
        })
    }
}

/// A fraction as a layout file writes it: four places, trailing zeros
/// dropped, so a half reads `0.5` and a third `0.3333`.
fn fraction(value: f32) -> String {
    let text = format!("{value:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-0" {
        "0".to_string()
    } else {
        text.to_string()
    }
}

/// `tile <x> <y> <w> <h> <key> [label...]`, or with `difference`,
/// `diff <x> <y> <w> <h> <key> [label...]` (MV-32).
///
/// Fields are split on runs of whitespace so the columns can be lined up
/// in the file, and the label is *everything left on the line* rather than
/// one more field — which is what lets a label be `Camera 1 — wide` with
/// no quoting for a person to get wrong.
fn parse_tile(line: usize, rest: &str, difference: bool) -> Result<LayoutTile, LayoutError> {
    let mut cursor = rest;
    let number = |what: &str, cursor: &mut &str| -> Result<f32, LayoutError> {
        let field = next_field(cursor).ok_or_else(|| {
            LayoutError::at(
                line,
                format!("a tile needs `x y w h key`, and {what} is missing"),
            )
        })?;
        field.parse::<f32>().map_err(|_| {
            LayoutError::at(
                line,
                format!("{what} should be a fraction of the window between 0 and 1, not `{field}`"),
            )
        })
    };
    let rect = FracRect {
        x: number("x", &mut cursor)?,
        y: number("y", &mut cursor)?,
        w: number("w", &mut cursor)?,
        h: number("h", &mut cursor)?,
    };
    let key = next_field(&mut cursor)
        .ok_or_else(|| {
            LayoutError::at(
                line,
                "a tile needs a key after its rectangle — one word, and what a controller routes to",
            )
        })?
        .to_string();
    let label = match cursor.trim() {
        "" => key.clone(),
        rest => rest.to_string(),
    };

    if !(rect.x.is_finite() && rect.y.is_finite() && rect.w.is_finite() && rect.h.is_finite()) {
        return Err(LayoutError::at(
            line,
            "a tile's rectangle has to be real numbers",
        ));
    }
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return Err(LayoutError::at(
            line,
            format!(
                "tile `{key}` has no area: w and h are fractions of the window and must be above 0"
            ),
        ));
    }
    if rect.x < -SLOP
        || rect.y < -SLOP
        || rect.x + rect.w > 1.0 + SLOP
        || rect.y + rect.h > 1.0 + SLOP
    {
        return Err(LayoutError::at(
            line,
            format!(
                "tile `{key}` falls outside the window: x+w is {:.4} and y+h is {:.4}, and both have to \
                 land within 0..1",
                rect.x + rect.w,
                rect.y + rect.h
            ),
        ));
    }
    Ok(LayoutTile {
        key,
        label,
        rect,
        difference,
    })
}

/// MV-12's difference tiles named the two tiles they subtracted, `diff …
/// <key> <a> <b> [label]`. Read now, those two words would begin the
/// label; when both are keys of picture tiles in the same file, they were
/// that pair, and are dropped. The tile keeps its own A and B like any
/// difference tile (MV-32), and a file the page writes back is the new
/// form.
fn drop_mv12_pairs(tiles: &mut [LayoutTile]) {
    let pictures: Vec<String> = tiles
        .iter()
        .filter(|tile| !tile.difference)
        .map(|tile| tile.key.clone())
        .collect();
    for tile in tiles.iter_mut().filter(|tile| tile.difference) {
        let mut words = tile.label.split_whitespace();
        let (Some(a), Some(b)) = (words.next(), words.next()) else {
            continue;
        };
        if a == b || !pictures.iter().any(|k| k == a) || !pictures.iter().any(|k| k == b) {
            continue;
        }
        let rest = tile.label.trim_start()[a.len()..].trim_start()[b.len()..].trim();
        tile.label = match rest {
            "" => tile.key.clone(),
            rest => rest.to_string(),
        };
    }
}

/// Take the next whitespace-separated field, leaving the rest of the line
/// in `cursor`.
fn next_field<'a>(cursor: &mut &'a str) -> Option<&'a str> {
    let trimmed = cursor.trim_start();
    if trimmed.is_empty() {
        *cursor = trimmed;
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(at) => {
            let (field, remainder) = trimmed.split_at(at);
            *cursor = remainder;
            Some(field)
        }
        None => {
            *cursor = "";
            Some(trimmed)
        }
    }
}

/// A [`Layout`] and which stream is showing in each of its tiles.
///
/// The mapping is explicit rather than positional because the interesting
/// case is the one the brief's acceptance names: a 2x2 layout with three
/// streams in it and the fourth tile honestly empty. Positional indexing
/// covers that only while the gap is at the end — patch a controller's
/// stream onto the *second* tile of an empty wall and the pictures would
/// walk. So a stream carries the tile it belongs to, a tile with no stream
/// draws its own emptiness, and neither count has to match the other.
///
/// Since MV-32 a stream carries its **place** ([`Layout::place`]): a tile,
/// or a difference tile's A or B. A stream in a difference tile's input is
/// received and held for the subtraction, and never drawn on its own.
#[derive(Debug, Clone, PartialEq)]
pub struct Composition {
    layout: Layout,
    /// One entry per stream, in the order `RunningSources` holds them.
    place_of_stream: Vec<usize>,
}

impl Composition {
    /// Streams fill the layout's tiles in order, which is what a tool that
    /// was given N sources on a command line wants. A difference tile
    /// (MV-12) is passed over: no stream draws in one.
    pub fn in_order(layout: Layout, streams: usize) -> Self {
        let place_of_stream = (0..layout.len())
            .filter(|&tile| !layout.tiles[tile].difference)
            .take(streams)
            .collect();
        Self {
            layout,
            place_of_stream,
        }
    }

    /// Streams land in the places named here — `place_of_stream[i]` is
    /// where stream `i` goes: a tile, or a difference tile's A or B
    /// ([`Layout::place`]).
    ///
    /// Refuses a place past the end of the layout, a difference tile
    /// itself, and two streams in one place: both would draw one picture
    /// over another and leave no way to tell which won.
    pub fn new(layout: Layout, place_of_stream: Vec<usize>) -> Result<Self, String> {
        let mut seen = vec![false; layout.place_count()];
        for (stream, &place) in place_of_stream.iter().enumerate() {
            let Some((tile, side)) = layout.place(place) else {
                return Err(format!(
                    "stream {stream} was put in tile {place}, and this layout has {} of them",
                    layout.len()
                ));
            };
            let label = layout.tiles()[tile].label();
            if !layout.takes_stream(place) {
                return Err(format!(
                    "stream {stream} was put in `{label}` itself, which shows a difference; \
                     put it in its A or B"
                ));
            }
            if std::mem::replace(&mut seen[place], true) {
                return Err(match side {
                    Some(side) => format!("two streams were put in `{label}` {}", side.letter()),
                    None => format!("two streams were put in tile `{label}`"),
                });
            }
        }
        Ok(Self {
            layout,
            place_of_stream,
        })
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The tile stream `stream` draws in, if it is drawn at all: not a
    /// stream in a difference tile's A or B (MV-32), which only the
    /// difference is made from.
    pub fn tile_of_stream(&self, stream: usize) -> Option<usize> {
        self.place_of_stream(stream)
            .filter(|&place| place < self.layout.len())
    }

    /// Which stream is showing in tile `tile`, if any.
    pub fn stream_in_tile(&self, tile: usize) -> Option<usize> {
        match tile < self.layout.len() {
            true => self.stream_in_place(tile),
            false => None,
        }
    }

    /// Where stream `stream` is: a tile, or a difference tile's input.
    pub fn place_of_stream(&self, stream: usize) -> Option<usize> {
        self.place_of_stream.get(stream).copied()
    }

    /// Which stream is in place `place`, if any.
    pub fn stream_in_place(&self, place: usize) -> Option<usize> {
        self.place_of_stream.iter().position(|&p| p == place)
    }

    /// The rectangle stream `stream` draws into, in physical pixels.
    pub fn cell(&self, stream: usize, width: u32, height: u32) -> Option<(f32, f32, f32, f32)> {
        self.tile_of_stream(stream)
            .map(|tile| self.layout.cell(tile, width, height))
    }

    /// The size this composition's window should open at.
    pub fn initial_window_size(&self) -> (u32, u32) {
        self.layout.initial_window_size()
    }
}

/// What was wrong with a layout file, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutError {
    /// The file it came from, once one is known.
    pub file: Option<String>,
    /// 1-based, so it matches what an editor shows. Zero means the
    /// complaint is about the file as a whole rather than a line in it.
    pub line: usize,
    pub message: String,
}

impl LayoutError {
    fn at(line: usize, message: impl Into<String>) -> Self {
        Self {
            file: None,
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.file, self.line) {
            (Some(file), 0) => write!(f, "{file}: {}", self.message),
            (Some(file), line) => write!(f, "{file} line {line}: {}", self.message),
            (None, 0) => write!(f, "{}", self.message),
            (None, line) => write!(f, "line {line}: {}", self.message),
        }
    }
}

impl std::error::Error for LayoutError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// MV-10: the text a settings page shows is a layout file that reads
    /// back as the same wall — every preset included.
    #[test]
    fn a_layout_written_out_reads_back_as_the_same_tiles() {
        for name in Layout::preset_names() {
            let preset = Layout::preset(name).expect("a preset");
            let text = preset.to_text();
            let back = Layout::parse(&text)
                .unwrap_or_else(|e| panic!("{name} does not read back: {e}\n{text}"));
            assert_eq!(back.name(), preset.name(), "{name}");
            assert_eq!(back.len(), preset.len(), "{name}");
            for (a, b) in preset.tiles().iter().zip(back.tiles()) {
                assert_eq!((a.key(), a.label()), (b.key(), b.label()), "{name}");
                for (x, y) in [
                    (a.rect().x, b.rect().x),
                    (a.rect().y, b.rect().y),
                    (a.rect().w, b.rect().w),
                    (a.rect().h, b.rect().h),
                ] {
                    assert!((x - y).abs() < 0.0001, "{name}: {x} vs {y}");
                }
                // And to the pixel, on the raster a wall is most often sent at.
                let i = preset.index_of(a.key()).expect("the tile");
                let (pa, pb) = (preset.cell(i, 1920, 1080), back.cell(i, 1920, 1080));
                assert!(
                    (pa.0 - pb.0).abs() <= 1.0 && (pa.2 - pb.2).abs() <= 1.0,
                    "{name}"
                );
            }
        }
    }

    /// MV-10: a tile renamed on the settings page keeps its key.
    #[test]
    fn a_tile_is_renamed_without_changing_what_it_is() {
        let mut layout = Layout::preset("2x2").expect("a preset");
        assert!(layout.relabel("2", "Camera 2 # the wide one"));
        let tile = &layout.tiles()[1];
        assert_eq!((tile.key(), tile.label()), ("2", "Camera 2  the wide one"));
        assert!(!layout.relabel("nine", "Nope"), "no such tile");
        assert!(!layout.relabel("1", "  "), "a blank name is not a name");
        assert_eq!(layout.tiles()[0].label(), "Tile 1");
        // And the name survives the file format.
        let back = Layout::parse(&layout.to_text()).expect("reads back");
        assert_eq!(back.tiles()[1].label(), "Camera 2  the wide one");
    }

    #[test]
    fn a_grid_preset_divides_the_window_exactly() {
        let layout = Layout::preset("2x2").expect("2x2 is a preset");
        assert_eq!(layout.len(), 4);
        assert_eq!(layout.cell(0, 960, 540), (0.0, 0.0, 480.0, 270.0));
        assert_eq!(layout.cell(3, 960, 540), (480.0, 270.0, 480.0, 270.0));
    }

    #[test]
    fn the_default_grid_is_the_one_the_viewer_has_always_drawn() {
        for count in 1..=9usize {
            let layout = Layout::grid(count);
            let (columns, rows) = crate::app::grid(count);
            for index in 0..count {
                assert_eq!(
                    layout.cell(index, 1440, 900),
                    crate::app::cell(index, columns, rows, 1440, 900),
                    "{count} streams, tile {index}"
                );
            }
        }
    }

    #[test]
    fn a_custom_layout_renders_as_written() {
        let layout = Layout::parse(
            "# one large, three small\n\
             name Studio A\n\
             \n\
             tile 0    0    0.75 1      pgm  Programme\n\
             tile 0.75 0    0.25 0.3333 cam1 Camera 1\n\
             tile 0.75 0.3333 0.25 0.3333 cam2 Camera 2\n\
             tile 0.75 0.6666 0.25 0.3334 cam3 Camera 3\n",
        )
        .expect("a well-formed layout");
        assert_eq!(layout.name(), Some("Studio A"));
        assert_eq!(layout.len(), 4);
        assert_eq!(layout.tiles()[0].key(), "pgm");
        assert_eq!(layout.tiles()[0].label(), "Programme");
        assert_eq!(layout.cell(0, 1600, 900), (0.0, 0.0, 1200.0, 900.0));
        // The three down the right edge start where the large one ends and
        // stack without a seam: each one's bottom is the next one's top.
        let (x1, y1, w1, h1) = layout.cell(1, 1600, 900);
        let (x2, y2, _, h2) = layout.cell(2, 1600, 900);
        let (_, y3, _, h3) = layout.cell(3, 1600, 900);
        assert_eq!((x1, y1, w1), (1200.0, 0.0, 400.0));
        assert_eq!(x2, 1200.0);
        assert_eq!(y2, y1 + h1, "tile 2 starts where tile 1 ends");
        assert_eq!(y3, y2 + h2, "tile 3 starts where tile 2 ends");
        assert_eq!(
            y3 + h3,
            900.0,
            "the column reaches the bottom of the window"
        );
    }

    #[test]
    fn a_label_defaults_to_the_key_and_may_contain_spaces() {
        let layout = Layout::parse("tile 0 0 0.5 1 pgm\ntile 0.5 0 0.5 1 cam1 Camera 1 — wide\n")
            .expect("well-formed");
        assert_eq!(layout.tiles()[0].label(), "pgm");
        assert_eq!(layout.tiles()[1].key(), "cam1");
        assert_eq!(layout.tiles()[1].label(), "Camera 1 — wide");
    }

    #[test]
    fn keys_find_their_tile_so_a_route_lands_where_it_was_sent() {
        let layout = Layout::parse("tile 0 0 0.5 1 left\ntile 0.5 0 0.5 1 right\n").unwrap();
        assert_eq!(layout.index_of("right"), Some(1));
        assert_eq!(layout.index_of("middle"), None);
    }

    /// Every one of these is a blank window if it is not caught here.
    #[test]
    fn a_malformed_file_is_a_named_error() {
        let cases = [
            ("", "no tiles"),
            ("tile 0 0 0.5\n", "is missing"),
            ("tile 0 0 half 1 pgm\n", "not `half`"),
            ("tile 0 0 0 1 pgm\n", "no area"),
            ("tile 0.5 0 0.75 1 pgm\n", "outside the window"),
            ("tile 0 0 1 1\n", "needs a key"),
            (
                "tile 0 0 0.5 1 pgm\ntile 0.5 0 0.5 1 pgm\n",
                "second tile keyed",
            ),
            ("grid 2x2\n", "not something a layout file says"),
            ("name\n", "needs a name"),
            ("name A\nname B\n", "second `name`"),
        ];
        for (text, expected) in cases {
            let error = Layout::parse(text).expect_err(&format!("{text:?} should be refused"));
            assert!(
                error.message.contains(expected),
                "{text:?} said {:?}, which does not mention {expected:?}",
                error.message
            );
        }
    }

    #[test]
    fn an_error_names_the_line_the_way_an_editor_numbers_it() {
        let error = Layout::parse("# a comment\n\ntile 0 0 1 1 pgm\ntile nope 0 1 1 cam\n")
            .expect_err("line 4 is wrong");
        assert_eq!(error.line, 4);
        assert_eq!(error.to_string(), format!("line 4: {}", error.message));
    }

    #[test]
    fn hand_written_thirds_are_accepted() {
        // 0.3333 * 3 is not 1, and refusing arithmetic a person did
        // correctly would make the format unusable.
        Layout::parse("tile 0 0 1 0.3333 a\ntile 0 0.3333 1 0.3333 b\ntile 0 0.6666 1 0.3334 c\n")
            .expect("thirds are fine");
    }

    #[test]
    fn a_tile_never_leaves_the_window() {
        let layout = Layout::parse("tile 0 0 1 1 whole\n").unwrap();
        let (x, y, w, h) = layout.cell(0, 1366, 768);
        assert_eq!((x, y, w, h), (0.0, 0.0, 1366.0, 768.0));
        // Past the last tile, which the render pass never asks for.
        let (x, y, w, h) = layout.cell(7, 1366, 768);
        assert!(x + w <= 1366.0 && y + h <= 768.0);
    }

    #[test]
    fn one_plus_five_is_one_large_tile_and_five_small_ones() {
        let layout = Layout::preset("1+5").expect("a preset");
        assert_eq!(layout.len(), 6);
        let (_, _, w, h) = layout.cell(0, 900, 900);
        assert_eq!((w, h), (600.0, 600.0));
        for index in 1..6 {
            let (_, _, w, h) = layout.cell(index, 900, 900);
            assert_eq!((w, h), (300.0, 300.0), "tile {index}");
        }
    }

    #[test]
    fn three_streams_in_a_two_by_two_leave_the_fourth_tile_empty() {
        let layout = Layout::preset("2x2").unwrap();
        let composition = Composition::in_order(layout, 3);
        assert_eq!(composition.stream_in_tile(0), Some(0));
        assert_eq!(composition.stream_in_tile(2), Some(2));
        assert_eq!(
            composition.stream_in_tile(3),
            None,
            "the fourth tile has nothing in it"
        );
        // And the three that are fed draw in their own quadrants.
        assert_eq!(
            composition.cell(0, 960, 540),
            Some((0.0, 0.0, 480.0, 270.0))
        );
        assert_eq!(composition.cell(3, 960, 540), None);
    }

    #[test]
    fn a_stream_can_sit_in_a_tile_that_is_not_its_own_index() {
        // The case positional indexing gets wrong: the gap is in the
        // middle, not at the end.
        let layout = Layout::preset("2x2").unwrap();
        let composition = Composition::new(layout, vec![0, 3]).expect("two tiles, two streams");
        assert_eq!(composition.stream_in_tile(0), Some(0));
        assert_eq!(composition.stream_in_tile(1), None);
        assert_eq!(composition.stream_in_tile(3), Some(1));
        assert_eq!(
            composition.cell(1, 960, 540),
            Some((480.0, 270.0, 480.0, 270.0)),
            "the second stream draws bottom-right, not top-right"
        );
    }

    #[test]
    fn two_streams_cannot_be_put_in_one_tile() {
        let layout = Layout::parse("tile 0 0 0.5 1 left\ntile 0.5 0 0.5 1 right\n").unwrap();
        let error =
            Composition::new(layout.clone(), vec![1, 1]).expect_err("one tile, two streams");
        assert!(error.contains("right"), "{error}");
        let error = Composition::new(layout, vec![0, 5]).expect_err("no such tile");
        assert!(error.contains("tile 5"), "{error}");
    }

    /// Raw left, compressed right, the same size on one row — so the two
    /// pictures a person compares are the same scale and read straight
    /// across — and keyed so a command line names which is which.
    #[test]
    fn the_latency_pair_is_raw_beside_coded_at_the_same_size() {
        let layout = Layout::preset("latency-pair").expect("a preset");
        assert_eq!(layout.len(), 2, "two counter tiles and no grey (MV-32)");
        assert_eq!(layout.index_of("raw"), Some(0));
        assert_eq!(layout.index_of("coded"), Some(1));
        let (lx, ly, lw, lh) = layout.cell(0, 1920, 1080);
        let (rx, ry, rw, rh) = layout.cell(1, 1920, 1080);
        assert_eq!((lw, lh), (rw, rh), "the same size");
        assert_eq!(ly, ry, "on one row");
        assert!(lx < rx, "raw on the left");
        assert_eq!(lx + lw, rx, "and meeting with no seam");
    }

    /// The pair's pictures are letterboxed, with a bar beneath each for
    /// its UMD (MV-12's finding): a 16:9 picture the tile's width is
    /// shorter than the tile.
    #[test]
    fn the_latency_pairs_umds_sit_beneath_the_pictures() {
        let layout = Layout::preset("latency-pair").expect("a preset");
        let (_, _, pw, ph) = layout.cell(0, 1920, 1080);
        assert!(pw * 9.0 / 16.0 + 120.0 <= ph, "{pw}x{ph}");
        assert!(!layout.tiles().iter().any(LayoutTile::is_difference));
    }

    /// MV-32: a difference tile has two places of its own, A and B, after
    /// the tiles; a stream goes in either, and none in the tile itself.
    #[test]
    fn a_difference_tile_has_an_a_and_a_b_of_its_own() {
        let layout = Layout::parse(
            "tile 0 0 0.5 1 pgm Programme
             diff 0.5 0 0.5 0.5 check Raw − PyroWave
             diff 0.5 0.5 0.5 0.5 other
",
        )
        .expect("well-formed");
        assert!(layout.tiles()[1].is_difference());
        assert_eq!(layout.tiles()[1].label(), "Raw − PyroWave");
        assert_eq!(layout.place_count(), 3 + 4);
        assert_eq!(layout.side_place(0, Side::A), None, "a picture tile");
        assert_eq!(layout.side_place(1, Side::A), Some(3));
        assert_eq!(layout.side_place(1, Side::B), Some(4));
        assert_eq!(layout.side_place(2, Side::B), Some(6));
        for place in 0..layout.place_count() {
            match layout.place(place) {
                Some((tile, Some(side))) => assert_eq!(layout.side_place(tile, side), Some(place)),
                Some((tile, None)) => assert_eq!(tile, place),
                None => panic!("place {place}"),
            }
        }
        assert_eq!(layout.place(7), None);
        assert!(layout.takes_stream(0) && !layout.takes_stream(1) && layout.takes_stream(4));

        // Streams in A and B are held for the difference, never drawn.
        let composition = Composition::new(layout.clone(), vec![4, 0, 3]).expect("fine");
        assert_eq!(composition.tile_of_stream(1), Some(0));
        assert_eq!(composition.tile_of_stream(0), None, "B is not drawn");
        assert_eq!(composition.cell(2, 1920, 1080), None, "nor is A");
        assert_eq!(composition.stream_in_place(3), Some(2));
        assert_eq!(composition.stream_in_tile(1), None);

        let error = Composition::new(layout.clone(), vec![1]).expect_err("the tile itself");
        assert!(error.contains("its A or B"), "{error}");
        let error = Composition::new(layout, vec![3, 3]).expect_err("two in A");
        assert!(error.contains("Raw − PyroWave` A"), "{error}");
    }

    /// MV-32: written and read back; and any tile of a preset can be
    /// made one, keeping its key and name.
    #[test]
    fn a_difference_tile_is_written_read_back_and_switched() {
        let layout = Layout::parse(
            "tile 0 0 0.5 1 a
diff 0.5 0 0.5 1 d Difference
",
        )
        .expect("well-formed");
        let back = Layout::parse(&layout.to_text()).expect("reads back");
        assert_eq!(back, layout);
        let bare = Layout::parse(
            "diff 0 0 1 1 d
",
        )
        .expect("a layout of one difference");
        assert_eq!(bare.tiles()[0].label(), "d");

        let mut quad = Layout::preset("2x2").expect("a preset");
        assert!(quad.set_difference("4", true));
        assert!(!quad.set_difference("9", true));
        assert!(quad.tiles()[3].is_difference());
        assert_eq!(quad.tiles()[3].label(), "Tile 4");
        assert_eq!(quad.place_count(), 6);
        assert!(quad.set_difference("4", false));
        assert_eq!(quad, Layout::preset("2x2").expect("a preset"));

        let alone = Layout::preset("difference").expect("a preset");
        assert_eq!(alone.len(), 1);
        assert!(alone.tiles()[0].is_difference());
        assert_eq!(alone.tiles()[0].key(), "diff");
    }

    /// MV-12's form named the two tiles it subtracted. A file written
    /// then reads as a difference tile with its own A and B, and its
    /// label is the label, not the pair.
    #[test]
    fn an_mv12_difference_line_still_reads() {
        let layout = Layout::parse(
            "tile 0 0 0.5 0.625 raw Uncompressed (2110-20)
             tile 0.5 0 0.5 0.625 coded Compressed (2110-22)
             diff 0.1875 0.625 0.625 0.375 diff raw coded Difference (raw − coded)
             diff 0 0 0.1 0.1 bare raw coded
             diff 0 0 0.1 0.1 words two words
",
        )
        .expect("MV-12's latency-pair, as its settings page wrote it");
        assert!(layout.tiles()[2].is_difference());
        assert_eq!(layout.tiles()[2].label(), "Difference (raw − coded)");
        assert_eq!(layout.tiles()[3].label(), "bare");
        assert_eq!(layout.tiles()[4].label(), "two words", "not tile keys");
    }

    #[test]
    fn an_unknown_preset_is_none_rather_than_a_guess() {
        assert!(Layout::preset("2x3").is_none());
        for name in Layout::preset_names() {
            assert!(Layout::preset(name).is_some(), "{name} is advertised");
        }
    }
}
