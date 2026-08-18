//! Shared YCbCr 4:2:2 10-bit → RGB8 conversion and PNG writing.
//!
//! Used by `probe dump` (pcap frames) and `probe live` (session frames)
//! alike — one convert-and-write path so a PNG from either command means
//! the same thing.

use st2110_core::convert::{self, Rgb8};
use st2110_core::pgroup::{self, PixelGroup};
use std::io::BufWriter;
use std::path::Path;

/// Converts `height` rows of wire-native 4:2:2 10-bit pgroups (`row_bytes`
/// each) into interleaved RGB8 bytes, row-major.
pub fn frame_to_rgb_bytes(frame: &[u8], width: u32, height: u32, row_bytes: usize) -> Vec<u8> {
    let pgroups_per_row = width as usize / 2;
    let mut out = Vec::with_capacity(width as usize * height as usize * 3);
    let mut pgroups = vec![PixelGroup::default(); pgroups_per_row];
    let mut pixels = vec![Rgb8::default(); width as usize];
    for row in 0..height as usize {
        let row_data = &frame[row * row_bytes..(row + 1) * row_bytes];
        pgroup::unpack(row_data, &mut pgroups)
            .expect("row_bytes matches pgroup count by construction");
        convert::pgroups_to_rgb8(&pgroups, &mut pixels);
        for p in &pixels {
            out.push(p.r);
            out.push(p.g);
            out.push(p.b);
        }
    }
    out
}

pub fn write_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgb).map_err(|e| e.to_string())?;
    Ok(())
}
