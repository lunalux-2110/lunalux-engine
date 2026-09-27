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
//! | routed | the source — `the-brain · Pattern 1` | the slot — `Tile 1` |
//! | unrouted | the slot — `Tile 1` | — |
//!
//! "The tile name from the layout is the *slot* name, shown small; the
//! routed source is the big text" — and an unrouted tile says its slot
//! name and nothing else, with NO SIGNAL across its middle.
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
    /// What is routed to it, when anything is: `the-brain · Pattern 1`.
    pub source: Option<String>,
}

impl Umd {
    /// The big line: the source when there is one, the slot when not.
    pub fn big(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.slot)
    }

    /// The small line: the slot, under a source — and nothing on a tile
    /// that is only saying its slot already.
    pub fn small(&self) -> Option<&str> {
        self.source.as_ref().map(|_| self.slot.as_str())
    }
}

/// What a stream is called on a wall (MV-09).
///
/// - A stream described by an SDP is its session name (`s=`). A LunaLux
///   sender's already names its machine (`the-brain · Pattern 1`, see
///   `lunalux_config::Config::stream_name`) and is used as it is; any
///   other is followed by the address it comes from, which is what tells
///   two converters' identical names apart.
/// - One with no usable name is its address.
/// - A synthetic stream and a replayed capture say so.
pub fn source_name(spec: &SourceSpec) -> String {
    match spec {
        SourceSpec::Live {
            sdp: Some(sdp),
            addr,
            port,
            ..
        } => {
            let Ok(parsed) = lunalux_sdp::parse(&sdp.text) else {
                return sdp.what.clone();
            };
            let description = parsed.description;
            let origin = description.origin.unicast_address.trim().to_string();
            let origin = (!origin.is_empty() && origin != "0.0.0.0").then_some(origin);
            let media = description.media.first();
            let destination = media
                .and_then(|m| m.connection.as_ref())
                .or(description.connection.as_ref())
                .map(|c| c.address.split('/').next().unwrap_or_default().to_string())
                .or(addr.map(|a| a.to_string()))
                .map(|group| match port.or(media.map(|m| m.port)) {
                    Some(port) => format!("{group}:{port}"),
                    None => group,
                });
            named(
                description.session_name.trim(),
                origin.or(destination).as_deref(),
            )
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

/// A session name and where it comes from, as the wall says them.
fn named(session: &str, from: Option<&str>) -> String {
    let usable = !session.is_empty() && session != "-";
    match (usable, from) {
        // Already carries its machine: say it as it is.
        (true, _) if session.contains(STREAM_NAME_SEPARATOR) => session.to_string(),
        (true, Some(from)) => format!("{session}{STREAM_NAME_SEPARATOR}{from}"),
        (true, None) => session.to_string(),
        (false, Some(from)) => from.to_string(),
        (false, None) => "a routed stream".to_string(),
    }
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
/// UMD has always been in: a plate, the small line above the big one.
///
/// Drawn by the window in points and by the wall in pixels, with the same
/// arithmetic; that is the whole of "the same font and placement".
pub fn paint_umd(painter: &egui::Painter, cell: egui::Rect, umd: &Umd, style: UmdStyle) {
    let room = (cell.width() - 2.0 * (style.inset + style.pad)).max(1.0);
    if cell.height() < style.big + 2.0 * (style.inset + style.pad) {
        // No room for even the big line: an empty tile is its own answer.
        return;
    }
    let big = line(painter, umd.big(), style.big, BIG_INK, room);
    let small = umd
        .small()
        .map(|text| line(painter, text, style.small, SMALL_INK, room));
    let text_w = big.size().x.max(small.as_ref().map_or(0.0, |s| s.size().x));
    let text_h = big.size().y + small.as_ref().map_or(0.0, |s| s.size().y);
    let plate = egui::Rect::from_min_size(
        egui::pos2(
            cell.min.x + style.inset,
            cell.max.y - style.inset - text_h - 2.0 * style.pad,
        ),
        egui::vec2(text_w + 2.0 * style.pad, text_h + 2.0 * style.pad),
    );
    painter.rect_filled(plate, 0.0, PLATE);
    let mut at = plate.min + egui::vec2(style.pad, style.pad);
    if let Some(small) = small {
        let height = small.size().y;
        painter.galley(at, small, SMALL_INK);
        at.y += height;
    }
    painter.galley(at, big, BIG_INK);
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

    fn live(sdp: &str) -> SourceSpec {
        SourceSpec::Live {
            sdp: Some(SdpInput {
                what: "test".to_string(),
                text: sdp.to_string(),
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

    fn sdp(origin: &str, name: &str) -> String {
        format!(
            "v=0\r\no=- 1 1 IN IP4 {origin}\r\ns={name}\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.21.10.1/64\r\n\
             a=rtpmap:96 raw/90000\r\n"
        )
    }

    /// The owner's two machines' patterns, told apart.
    #[test]
    fn a_lunalux_stream_is_shown_by_the_name_it_carries() {
        let a = source_name(&live(&sdp("10.0.0.12", "the-brain · Pattern 1")));
        let b = source_name(&live(&sdp("10.0.0.100", "prawnstar · Pattern 1")));
        assert_eq!(a, "the-brain · Pattern 1");
        assert_eq!(b, "prawnstar · Pattern 1");
        assert_ne!(a, b);
    }

    /// A stream from somewhere else names itself however it likes — two
    /// converters both called `Output 1` are told apart by where they are.
    #[test]
    fn any_other_stream_is_its_name_and_where_it_comes_from() {
        assert_eq!(
            source_name(&live(&sdp("10.0.0.2", "Output 1"))),
            "Output 1 · 10.0.0.2"
        );
        assert_eq!(
            source_name(&live(&sdp("0.0.0.0", "-"))),
            "239.21.10.1:5004",
            "no name and no origin: where it is"
        );
    }

    #[test]
    fn a_routed_tile_says_its_source_big_and_its_slot_small() {
        let routed = Umd {
            slot: "Tile 1".into(),
            source: Some("the-brain · Pattern 1".into()),
        };
        assert_eq!(routed.big(), "the-brain · Pattern 1");
        assert_eq!(routed.small(), Some("Tile 1"));
    }

    /// "TILE n is what an unrouted tile says, nothing else."
    #[test]
    fn an_unrouted_tile_says_its_slot_and_nothing_else() {
        let empty = Umd {
            slot: "Tile 3".into(),
            source: None,
        };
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

    /// The painter, run: a routed tile's plate sits in its bottom-left
    /// corner, inside the tile, and carries two lines.
    #[test]
    fn the_plate_sits_in_the_bottom_left_of_its_own_tile() {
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
                },
                UmdStyle::for_cell(cell.height(), 0.0),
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
        assert_eq!(plates.len(), 1, "one plate");
        let plate = plates[0];
        assert!(cell.contains_rect(plate), "{plate:?} inside {cell:?}");
        assert!(plate.left() - cell.left() < 20.0, "at the left");
        assert!(cell.bottom() - plate.bottom() < 20.0, "at the bottom");
        let texts = output
            .shapes
            .iter()
            .filter(|clipped| matches!(clipped.shape, egui::Shape::Text(_)))
            .count();
        assert_eq!(texts, 2, "a big line and a small one");
    }
}
