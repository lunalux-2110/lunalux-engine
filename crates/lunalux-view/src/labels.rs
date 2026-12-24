//! A tile's words — its UMD — decided once and drawn by one renderer, on
//! the window and on the wire alike (MV-09).
//!
//! # Why one renderer
//!
//! MV-04 gave the wire its own text: a 5x7 bitmap font burnt into the
//! planes, beside the window's egui labels, on the argument that the two
//! outputs had different constraints. The owner, at the bench day, on an
//! SDI monitor fed by the re-send: *"The output of it looks different over
//! 2110 than on the Mac window. The font is different and it only says
//! TILE 1 TILE 2 … vs the tile and the name of the source. So the UMDs
//! should be part of the layout and can't just be ignored."*
//!
//! So there is now one of everything:
//!
//! - **one set of words** — [`Umd`], built from a tile's slot name and what
//!   is routed to it ([`source_name`]);
//! - **one style**, sized from the tile's own height ([`UmdStyle`]), so a
//!   UMD takes the same share of its tile whatever raster it is drawn at;
//! - **one painter** — [`paint_umd`] and [`paint_no_signal`], egui shapes
//!   and egui's font.
//!
//! The window calls the painter in window points. The wall calls the very
//! same painter in wall pixels, in a pass of its own laid out on the window
//! thread (`app.rs`), which the render thread paints into an RGBA texture
//! and the compositor blends into the 10-bit planes as legal Y′CbCr
//! (`compose.rs`). The text on an SDI monitor is the text in the window,
//! in the same font, in the same place.
//!
//! # What a tile says
//!
//! | Tile | Big line | Small line |
//! |---|---|---|
//! | routed, LunaLux | `studio-mac · Pattern 1` | `239.21.10.1:5004 · 10.0.0.12` |
//! | routed, anything else | `BMD Unit A · SDI 1` | `239.1.1.1:5004 · 10.0.0.2` |
//! | unrouted | the slot — `Tile 1` | — |
//!
//! One shape for every source (MV-18): the big line is `<device> ·
//! <source>`, the small line beneath it is the group and port the tile is
//! subscribed to and the sender's address. An unrouted tile says its slot
//! name and nothing else, with NO SIGNAL across its middle. Each line can
//! be switched off on the wall's page ([`UmdLines`]).
//!
//! # This module is the style sheet
//!
//! Everything below is a **product choice** — sizes, colours, where the
//! plate sits. None of it is forced by the format, and all of it is the
//! sort of thing an operator will have an opinion about; it lives in one
//! place so that opinion costs one edit, and moves both outputs at once.

use crate::source::SourceSpec;

pub use lunalux_config::STREAM_NAME_SEPARATOR;

// --- product choices -------------------------------------------------

/// The big line's height as a share of the tile's height. At 1080p a 2x2
/// wall's tiles are 540 tall, which makes this 30 px: legible on a monitor
/// across a gallery, and out of the picture's way.
const TEXT_SHARE: f32 = 0.055;

/// The small line, as a share of the big one.
const SMALL_SHARE: f32 = 0.62;

/// The NO SIGNAL line, as a multiple of the big one: it is read from
/// further away than a name is.
const NO_SIGNAL_SCALE: f32 = 1.6;

/// Padding inside the plate, and the plate's distance from the tile's
/// edge, as shares of the big line's height.
const PAD_SHARE: f32 = 0.28;
const INSET_SHARE: f32 = 0.3;

/// What an unfed tile says across its middle.
pub const NO_SIGNAL_TEXT: &str = "NO SIGNAL";

/// The plate: opaque black, square — legal black on the wire (RGB 0 is
/// Y′ 64), and nothing for a blend to bleed at the corners.
const PLATE: egui::Color32 = egui::Color32::BLACK;
/// The big line: near-white rather than peak, so the burnt-in text sits
/// inside legal range with room to spare after a codec's ringing.
const BIG_INK: egui::Color32 = egui::Color32::from_gray(0xEB);
/// The small line: a step down, so the eye goes to the source first.
const SMALL_INK: egui::Color32 = egui::Color32::from_gray(0xA8);

// --- the words ---------------------------------------------------------

/// What one tile says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Umd {
    /// The tile's own name, from the layout: `Tile 1`, `Program`.
    pub slot: String,
    /// What is routed to it, when anything is: `BMD Unit A · SDI 1`,
    /// `studio-mac · Pattern 1` ([`source_name`]).
    pub source: Option<String>,
    /// Where that arrives from: `239.21.10.1:5004 · 10.0.0.2`
    /// ([`source_address`]).
    pub address: Option<String>,
    /// Whether this is the tile being heard (MV-11): a speaker mark leads
    /// the plate, on the window and on the wire alike, since the wall's
    /// sound output carries this tile's sound.
    pub heard: bool,
}

impl Umd {
    /// A tile's words: its slot, and whatever is routed to it.
    pub fn of(slot: &str, routed: Option<&SourceSpec>) -> Self {
        Self {
            slot: slot.to_string(),
            source: routed.map(source_name),
            address: routed.and_then(source_address),
            heard: false,
        }
    }

    /// The same words, with the speaker mark or without (MV-11).
    pub fn heard(mut self, heard: bool) -> Self {
        self.heard = heard;
        self
    }

    /// The big line: the source when there is one, the slot when not.
    pub fn big(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.slot)
    }

    /// The small line: where the source arrives from — and nothing on a
    /// tile that is only saying its slot.
    pub fn small(&self) -> Option<&str> {
        self.source.as_ref().and(self.address.as_deref())
    }
}

/// Which of a UMD's lines are drawn — the page's per-line switches, and
/// the first knob of the UMD template system to come (MV-18). Both on is
/// the default; both off draws no plate at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UmdLines {
    /// The big line: the source's name (or an unrouted tile's slot).
    pub name: bool,
    /// The small line: group, port and sender address.
    pub address: bool,
}

impl UmdLines {
    pub const ALL: Self = Self {
        name: true,
        address: true,
    };
}

impl Default for UmdLines {
    fn default() -> Self {
        Self::ALL
    }
}

/// What a stream is called on a wall — a UMD's big line (MV-09, MV-18).
///
/// Every source reads the same way, `<device> · <source>`:
///
/// - A LunaLux sender's `s=` already says it (`studio-mac · Pattern 1`, see
///   `lunalux_config::Config::stream_name`) and is used as it is.
/// - Any other routed stream is what NMOS discovery calls it, when whoever
///   routed it knew ([`SdpInput::name`](crate::source::SdpInput::name)):
///   the sender's node and label, `BMD Unit A · SDI 1`.
/// - Failing both, its `s=`; failing that, its sender's address.
/// - A synthetic stream and a replayed capture say so.
///
/// Where it comes from is not part of the name any more: that is the small
/// line, [`source_address`].
pub fn source_name(spec: &SourceSpec) -> String {
    match spec {
        SourceSpec::Live { sdp: Some(sdp), .. } => {
            let Ok(parsed) = lunalux_sdp::parse(&sdp.text) else {
                return sdp.name.clone().unwrap_or_else(|| sdp.what.clone());
            };
            let session = parsed.description.session_name.trim().to_string();
            let session = (!session.is_empty() && session != "-").then_some(session);
            let networked = sdp
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty());
            let (destination, sender) = crate::chrome::source_endpoint(spec);
            match (session, networked) {
                // Already carries its machine: say it as it is.
                (Some(session), _) if session.contains(STREAM_NAME_SEPARATOR) => session,
                (_, Some(networked)) => networked.to_string(),
                (Some(session), None) => session,
                (None, None) => sender
                    .or(destination)
                    .unwrap_or_else(|| "a routed stream".to_string()),
            }
        }
        SourceSpec::Live {
            sdp: None,
            addr,
            port,
            ..
        } => match (addr, port) {
            (Some(addr), Some(port)) => format!("{addr}:{port}"),
            (Some(addr), None) => addr.to_string(),
            _ => "a live stream".to_string(),
        },
        SourceSpec::Synthetic { .. } => "synthetic".to_string(),
        SourceSpec::Pcap { path, .. } => path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "a capture".to_string()),
    }
}

/// Where a stream arrives from — a UMD's small line (MV-18): the group
/// and port the tile is subscribed to, then the sender's address,
/// `239.21.10.1:5004 · 10.0.0.2`. The owner: *"the multicast might
/// actually be more useful"*, so it comes first.
///
/// `None` for a stream with no description, whose big line is already its
/// address, and for one that is not on a network at all.
pub fn source_address(spec: &SourceSpec) -> Option<String> {
    if !matches!(spec, SourceSpec::Live { sdp: Some(_), .. }) {
        return None;
    }
    let (destination, sender) = crate::chrome::source_endpoint(spec);
    let line: Vec<String> = destination.into_iter().chain(sender).collect();
    (!line.is_empty()).then(|| line.join(STREAM_NAME_SEPARATOR))
}

// --- the style ---------------------------------------------------------

/// A UMD's sizes, in whatever unit the tile is measured in — points in
/// the window, pixels on the wire.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UmdStyle {
    pub big: f32,
    pub small: f32,
    pub pad: f32,
    pub inset: f32,
}

impl UmdStyle {
    /// The style for a tile `cell_height` tall. `floor` is the smallest
    /// big line worth drawing: a window dragged small still gets text it
    /// can read, where a wall's raster never needs the floor at all.
    pub fn for_cell(cell_height: f32, floor: f32) -> Self {
        let big = (cell_height * TEXT_SHARE).max(floor);
        Self {
            big,
            small: big * SMALL_SHARE,
            pad: big * PAD_SHARE,
            inset: big * INSET_SHARE,
        }
    }
}

// --- the painter ---------------------------------------------------------

/// One line, cut to `width` with an ellipsis rather than overflowing the
/// tile.
fn line(
    painter: &egui::Painter,
    text: &str,
    size: f32,
    color: egui::Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_string(),
        egui::FontId::proportional(size),
        color,
    );
    job.wrap = egui::text::TextWrapping {
        max_width: width.max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    painter.layout_job(job)
}

/// Draw `umd` in the bottom-left of `cell` — the corner a multiviewer's
/// UMD has always been in: a plate, the big line above the small one.
/// `lines` says which of the two are wanted; a tile with neither gets no
/// plate.
///
/// Drawn by the window in points and by the wall in pixels, with the same
/// arithmetic; that is the whole of "the same font and placement".
pub fn paint_umd(
    painter: &egui::Painter,
    cell: egui::Rect,
    umd: &Umd,
    style: UmdStyle,
    lines: UmdLines,
) {
    // MV-11: the speaker mark, a square the big line's height, leads the
    // plate of the tile being heard — even one drawing no words, since
    // which tile is on the sound output is never a thing to hide.
    let mark = if umd.heard { style.big } else { 0.0 };
    let mark_room = if umd.heard { mark + style.pad } else { 0.0 };
    let room = (cell.width() - 2.0 * (style.inset + style.pad) - mark_room).max(1.0);
    let big = lines
        .name
        .then(|| line(painter, umd.big(), style.big, BIG_INK, room));
    let small = umd
        .small()
        .filter(|_| lines.address)
        .map(|text| line(painter, text, style.small, SMALL_INK, room));
    let text_w = big
        .as_ref()
        .map_or(0.0, |b| b.size().x)
        .max(small.as_ref().map_or(0.0, |s| s.size().x));
    let text_h =
        big.as_ref().map_or(0.0, |b| b.size().y) + small.as_ref().map_or(0.0, |s| s.size().y);
    let inner_h = text_h.max(mark);
    let inner_w = if text_w > 0.0 {
        text_w + mark_room
    } else {
        mark
    };
    if inner_h <= 0.0 || cell.height() < inner_h + 2.0 * (style.inset + style.pad) {
        // Nothing asked for, or no room for it: an empty tile is its own
        // answer.
        return;
    }
    let plate = egui::Rect::from_min_size(
        egui::pos2(
            cell.min.x + style.inset,
            cell.max.y - style.inset - inner_h - 2.0 * style.pad,
        ),
        egui::vec2(inner_w + 2.0 * style.pad, inner_h + 2.0 * style.pad),
    );
    painter.rect_filled(plate, 0.0, PLATE);
    let mut at = plate.min + egui::vec2(style.pad, style.pad);
    if umd.heard {
        paint_speaker(
            painter,
            egui::Rect::from_min_size(at, egui::vec2(mark, mark)),
            BIG_INK,
        );
        at.x += mark_room;
    }
    if let Some(big) = big {
        let height = big.size().y;
        painter.galley(at, big, BIG_INK);
        at.y += height;
    }
    if let Some(small) = small {
        painter.galley(at, small, SMALL_INK);
    }
}

/// A speaker, filling the square `rect` (MV-11): a body, a cone, and two
/// waves. Drawn as shapes rather than as a glyph so it needs no font that
/// has one — the window's has no arrow, let alone a speaker (MV-17) — and
/// comes out the same in points on the window and pixels on the wire.
pub fn paint_speaker(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let at = |x: f32, y: f32| rect.min + egui::vec2(x * rect.width(), y * rect.height());
    painter.rect_filled(
        egui::Rect::from_min_max(at(0.08, 0.36), at(0.30, 0.64)),
        0.0,
        color,
    );
    painter.add(egui::Shape::convex_polygon(
        vec![
            at(0.30, 0.36),
            at(0.55, 0.14),
            at(0.55, 0.86),
            at(0.30, 0.64),
        ],
        color,
        egui::Stroke::NONE,
    ));
    let stroke = egui::Stroke::new((rect.width() * 0.07).max(1.0), color);
    let centre = at(0.55, 0.5);
    for radius in [0.17, 0.32] {
        let points: Vec<egui::Pos2> = (0..=8)
            .map(|step| {
                let angle = (-45.0 + 90.0 * step as f32 / 8.0).to_radians();
                centre
                    + egui::vec2(
                        angle.cos() * radius * rect.width(),
                        angle.sin() * radius * rect.height(),
                    )
            })
            .collect();
        painter.add(egui::Shape::line(points, stroke));
    }
}

/// Draw NO SIGNAL across the middle of `cell`, on its own plate — what
/// the wire says for a tile with no picture. Shrunk to fit rather than
/// cut: `NO S` reads as a fault, `NO SIGNAL` smaller reads as a state.
pub fn paint_no_signal(painter: &egui::Painter, cell: egui::Rect, style: UmdStyle) {
    let mut size = style.big * NO_SIGNAL_SCALE;
    let galley = loop {
        let galley = painter.layout_no_wrap(
            NO_SIGNAL_TEXT.to_string(),
            egui::FontId::proportional(size),
            BIG_INK,
        );
        let fits = galley.size().x + 2.0 * (style.pad + style.inset) <= cell.width();
        if fits || size <= style.big * 0.5 {
            break galley;
        }
        size *= 0.85;
    };
    if galley.size().x + 2.0 * style.pad > cell.width() {
        return;
    }
    let plate = egui::Rect::from_center_size(
        cell.center(),
        galley.size() + egui::vec2(2.0 * style.pad, 2.0 * style.pad),
    );
    painter.rect_filled(plate, 0.0, PLATE);
    painter.galley(
        plate.min + egui::vec2(style.pad, style.pad),
        galley,
        BIG_INK,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SdpInput;

    fn live_named(sdp: &str, name: Option<&str>) -> SourceSpec {
        SourceSpec::Live {
            sdp: Some(SdpInput {
                what: "test".to_string(),
                text: sdp.to_string(),
                name: name.map(str::to_string),
            }),
            addr: None,
            port: None,
            width: None,
            height: None,
            payload_type: None,
            iface: None,
            codec_dir: None,
        }
    }

    fn live(sdp: &str) -> SourceSpec {
        live_named(sdp, None)
    }

    fn sdp(origin: &str, name: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 {origin}\r\ns={name}\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.21.10.1/64\r\n\
             a=rtpmap:96 raw/90000\r\n"
        )
    }

    /// The owner's acceptance, a LunaLux tile: `the-brain · Pattern 1`,
    /// with its group and address beneath.
    #[test]
    fn a_lunalux_tile_reads_host_and_pattern_over_group_and_address() {
        let umd = Umd::of(
            "Tile 1",
            Some(&live(&sdp("10.0.0.155", "the-brain · Pattern 1"))),
        );
        assert_eq!(umd.big(), "the-brain · Pattern 1");
        assert_eq!(umd.small(), Some("239.21.10.1:5004 · 10.0.0.155"));
        // Two machines' patterns are still told apart.
        let other = source_name(&live(&sdp("10.0.0.100", "prawnstar · Pattern 1")));
        assert_ne!(umd.big(), other);
    }

    /// The owner's acceptance, a converter tile: the device and its input
    /// as NMOS discovery names them, not the box's bare `s=`.
    #[test]
    fn a_converter_tile_reads_device_and_input_over_group_and_address() {
        let umd = Umd::of(
            "Tile 2",
            Some(&live_named(
                &sdp("10.0.0.2", "SDI 1"),
                Some("BMD Unit A · SDI 1"),
            )),
        );
        assert_eq!(umd.big(), "BMD Unit A · SDI 1");
        assert_eq!(umd.small(), Some("239.21.10.1:5004 · 10.0.0.2"));
    }

    /// A LunaLux `s=` already says `<host> · <thing>`; NMOS's name for the
    /// same sender (`<node label>.<row>`) is not better, so it does not win.
    #[test]
    fn a_name_that_carries_its_machine_beats_the_networks() {
        let spec = live_named(
            &sdp("10.0.0.155", "the-brain · Pattern 1"),
            Some("LunaLux (10.0.0.155) · pattern-1"),
        );
        assert_eq!(source_name(&spec), "the-brain · Pattern 1");
    }

    /// Routed by hand, or by a controller that did not say: the stream's
    /// own name, and the address it comes from on the line beneath rather
    /// than glued to the name.
    #[test]
    fn with_no_network_name_a_stream_is_its_own() {
        let spec = live(&sdp("10.0.0.2", "Output 1"));
        assert_eq!(source_name(&spec), "Output 1");
        assert_eq!(
            source_address(&spec).as_deref(),
            Some("239.21.10.1:5004 · 10.0.0.2")
        );
        let nameless = live(&sdp("0.0.0.0", "-"));
        assert_eq!(source_name(&nameless), "239.21.10.1:5004");
        assert_eq!(
            source_address(&nameless).as_deref(),
            Some("239.21.10.1:5004")
        );
    }

    /// The sender is the address a source-specific stream is filtered to —
    /// the one its packets come from — ahead of whoever wrote the file.
    #[test]
    fn the_sender_is_the_source_filters_address() {
        let text = "v=0\r\no=- 1 1 IN IP4 10.9.9.9\r\ns=SDI 2\r\nt=0 0\r\n\
                    m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.1.1.2/64\r\n\
                    a=source-filter: incl IN IP4 239.1.1.2 10.0.0.2\r\n\
                    a=rtpmap:96 raw/90000\r\n";
        assert_eq!(
            source_address(&live(text)).as_deref(),
            Some("239.1.1.2:5004 · 10.0.0.2")
        );
    }

    /// "TILE n is what an unrouted tile says, nothing else."
    #[test]
    fn an_unrouted_tile_says_its_slot_and_nothing_else() {
        let empty = Umd::of("Tile 3", None);
        assert_eq!(empty.big(), "Tile 3");
        assert_eq!(empty.small(), None);
    }

    /// Same share of the tile, whatever the unit: a UMD on a 4K wall is
    /// twice the pixels of one at 1080p and the same size on the picture.
    #[test]
    fn a_umd_takes_the_same_share_of_its_tile_at_any_raster() {
        let hd = UmdStyle::for_cell(540.0, 0.0);
        let uhd = UmdStyle::for_cell(1080.0, 0.0);
        assert!((uhd.big - 2.0 * hd.big).abs() < 1e-3);
        assert!((hd.big - 29.7).abs() < 0.1, "{}", hd.big);
        // A window dragged small keeps a readable floor.
        assert_eq!(UmdStyle::for_cell(40.0, 11.0).big, 11.0);
    }

    /// The painter's output for one routed tile: its plates and how many
    /// lines of text.
    fn painted(lines: UmdLines) -> (egui::Rect, Vec<egui::Rect>, usize) {
        painted_heard(lines, false)
    }

    /// The same, for a tile being heard or not (MV-11).
    fn painted_heard(lines: UmdLines, heard: bool) -> (egui::Rect, Vec<egui::Rect>, usize) {
        let ctx = egui::Context::default();
        let cell = egui::Rect::from_min_size(egui::pos2(960.0, 540.0), egui::vec2(960.0, 540.0));
        ctx.begin_pass(egui::RawInput::default());
        {
            let painter = ctx.layer_painter(egui::LayerId::background());
            paint_umd(
                &painter,
                cell,
                &Umd {
                    slot: "Tile 4".into(),
                    source: Some("the-brain · Pattern 1".into()),
                    address: Some("239.21.10.1:5004 · 10.0.0.155".into()),
                    heard,
                },
                UmdStyle::for_cell(cell.height(), 0.0),
                lines,
            );
        }
        let mut output = ctx.end_pass();
        // epaint panics on a texture delta dropped unapplied (M3-05).
        output.textures_delta.clear();
        let plates: Vec<egui::Rect> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) => Some(rect.rect),
                _ => None,
            })
            .collect();
        let texts = output
            .shapes
            .iter()
            .filter(|clipped| matches!(clipped.shape, egui::Shape::Text(_)))
            .count();
        (cell, plates, texts)
    }

    /// The painter, run: a routed tile's plate sits in its bottom-left
    /// corner, inside the tile, and carries two lines.
    #[test]
    fn the_plate_sits_in_the_bottom_left_of_its_own_tile() {
        let (cell, plates, texts) = painted(UmdLines::ALL);
        assert_eq!(plates.len(), 1, "one plate");
        let plate = plates[0];
        assert!(cell.contains_rect(plate), "{plate:?} inside {cell:?}");
        assert!(plate.left() - cell.left() < 20.0, "at the left");
        assert!(cell.bottom() - plate.bottom() < 20.0, "at the bottom");
        assert_eq!(texts, 2, "a big line and a small one");
    }

    /// The page's switches: each line goes on its own, and with both off
    /// there is no empty plate left behind.
    #[test]
    fn each_line_can_be_switched_off() {
        let (_, plates, texts) = painted(UmdLines {
            name: true,
            address: false,
        });
        assert_eq!((plates.len(), texts), (1, 1));
        let (_, plates, texts) = painted(UmdLines {
            name: false,
            address: true,
        });
        assert_eq!((plates.len(), texts), (1, 1));
        let (_, plates, texts) = painted(UmdLines {
            name: false,
            address: false,
        });
        assert_eq!((plates.len(), texts), (0, 0));
    }

    /// MV-11: the tile being heard leads its plate with the speaker mark
    /// — the plate grows by the mark and keeps its words — and keeps a
    /// plate with the words switched off, since which tile is on the sound
    /// output is not hidden with the labels.
    #[test]
    fn the_tile_being_heard_leads_its_plate_with_a_speaker() {
        let (_, quiet, quiet_texts) = painted_heard(UmdLines::ALL, false);
        let (cell, heard, heard_texts) = painted_heard(UmdLines::ALL, true);
        assert_eq!(heard_texts, quiet_texts, "the words are unchanged");
        // The plate, and the speaker's body: two filled rectangles.
        assert_eq!(heard.len(), 2, "{heard:?}");
        let style = UmdStyle::for_cell(cell.height(), 0.0);
        let grew = heard[0].width() - quiet[0].width();
        assert!(
            (grew - (style.big + style.pad)).abs() < 1.0,
            "the plate grew by the mark and its gap: {grew}"
        );
        assert!(cell.contains_rect(heard[0]));
        assert!(heard[0].contains_rect(heard[1]), "the mark is on the plate");

        let (_, bare, texts) = painted_heard(
            UmdLines {
                name: false,
                address: false,
            },
            true,
        );
        assert_eq!(
            (bare.len(), texts),
            (2, 0),
            "a plate carrying the mark alone"
        );
    }
}
