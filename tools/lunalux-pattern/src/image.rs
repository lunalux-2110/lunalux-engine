//! Static image input: decode an 8-bit RGB PNG and encode it to 4:2:2
//! 10-bit pgroups via [`crate::color::rgb01_to_ycbcr10`].
//!
//! Chroma is subsampled by averaging each horizontally-adjacent pixel
//! pair's independently-encoded `Cb`/`Cr` — a fair, simple choice; the
//! matching decode path (`st2110_core::convert`) upsamples by co-sited
//! duplication instead, so a round trip through both is not bit-exact,
//! only visually so.

use std::path::Path;

use st2110_core::pgroup::PixelGroup;

use crate::color::{rgb01_to_ycbcr10, Rgb01};

/// Loads a PNG and encodes it to `(width, height, pgroups)`. Only 8-bit
/// RGB PNGs are supported (no alpha, no palette, no 16-bit) — anything
/// else is a clear error naming what was found, not a panic or a silent
/// reinterpretation.
pub fn load(path: &Path) -> Result<(u32, u32, Vec<PixelGroup>), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{}: not a valid PNG: {e}", path.display()))?;
    let info = reader.info();
    if info.color_type != png::ColorType::Rgb || info.bit_depth != png::BitDepth::Eight {
        return Err(format!(
            "{}: only 8-bit RGB PNGs are supported (found {:?}, {:?} bits) — re-export without alpha or a palette",
            path.display(),
            info.color_type,
            info.bit_depth
        ));
    }
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 {
        return Err(format!(
            "{}: image has zero width or height",
            path.display()
        ));
    }
    if width % 2 != 0 {
        return Err(format!(
            "{}: width {width} is odd; 4:2:2 needs an even width",
            path.display()
        ));
    }

    let mut buf = vec![
        0u8;
        reader.output_buffer_size().ok_or_else(|| format!(
            "{}: image is too large to decode",
            path.display()
        ))?
    ];
    reader
        .next_frame(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;

    let per_row = (width / 2) as usize;
    let mut pgroups = Vec::with_capacity(per_row * height as usize);
    for row in 0..height {
        let row_start = (row * width * 3) as usize;
        for pair in 0..per_row {
            let i0 = row_start + pair * 2 * 3;
            let i1 = i0 + 3;
            let px = |i: usize| Rgb01 {
                r: f64::from(buf[i]) / 255.0,
                g: f64::from(buf[i + 1]) / 255.0,
                b: f64::from(buf[i + 2]) / 255.0,
            };
            let (y0, cb0, cr0) = rgb01_to_ycbcr10(px(i0));
            let (y1, cb1, cr1) = rgb01_to_ycbcr10(px(i1));
            let cb = ((u32::from(cb0) + u32::from(cb1)) / 2) as u16;
            let cr = ((u32::from(cr0) + u32::from(cr1)) / 2) as u16;
            pgroups.push(PixelGroup { cb, y0, cr, y1 });
        }
    }
    Ok((width, height, pgroups))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufWriter;

    fn write_test_png(path: &Path, width: u32, height: u32, rgb: &[u8]) {
        let file = std::fs::File::create(path).unwrap();
        let w = BufWriter::new(file);
        let mut encoder = png::Encoder::new(w, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(rgb).unwrap();
    }

    #[test]
    fn a_solid_red_png_decodes_to_solid_red_pgroups() {
        let dir = std::env::temp_dir();
        let path = dir.join("lunalux_pattern_test_red.png");
        let mut rgb = Vec::new();
        for _ in 0..(4 * 2) {
            rgb.extend_from_slice(&[255, 0, 0]);
        }
        write_test_png(&path, 4, 2, &rgb);

        let (width, height, pgroups) = load(&path).unwrap();
        assert_eq!((width, height), (4, 2));
        assert_eq!(pgroups.len(), 4);
        let expected = crate::color::parse_color("red").unwrap();
        for pg in pgroups {
            assert_eq!((pg.y0, pg.cb, pg.cr), expected);
            assert_eq!(pg.y1, expected.0);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_odd_width_png_is_a_clear_error() {
        let dir = std::env::temp_dir();
        let path = dir.join("lunalux_pattern_test_odd.png");
        write_test_png(&path, 3, 2, &[0u8; 3 * 2 * 3]);
        let err = load(&path).unwrap_err();
        assert!(err.contains("odd"));
        let _ = std::fs::remove_file(&path);
    }
}
