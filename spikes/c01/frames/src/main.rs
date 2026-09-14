//! C-01: content preparation and quality analysis for the PyroWave recon.
//!
//! Three jobs, none of which belongs in the engine:
//!
//! * `gen` renders LunaLux's own test patterns — the real generator code,
//!   compiled in from `tools/lunalux-pattern/src`, not a lookalike — into
//!   planar 4:2:2 10-bit files, and derives the 4:4:4 / 4:2:0 and 8-bit
//!   forms a codec that cannot take 4:2:2 would have to be fed.
//! * `psnr` takes a decoded plane set back to 4:2:2 10-bit and compares it
//!   with the original, so the number includes every conversion the wire
//!   format would have paid, not just the codec's own error.
//! * `png` renders any plane set (optionally a crop, optionally magnified)
//!   so the artefacts can be looked at, which is how "visually transparent"
//!   is actually judged.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use st2110_core::pgroup::{self, PixelGroup};

#[path = "../../../../tools/lunalux-pattern/src/color.rs"]
mod color;
#[path = "../../../../tools/lunalux-pattern/src/overlay.rs"]
mod overlay;
#[path = "../../../../tools/lunalux-pattern/src/tone.rs"]
mod tone;
#[path = "../../../../tools/lunalux-pattern/src/sync_test.rs"]
mod sync_test;
#[path = "../../../../tools/lunalux-pattern/src/patterns.rs"]
mod patterns;

use patterns::{FrameContext, Pattern};

const W: u32 = 1920;
const H: u32 = 1080;

/// One image as three planes of 10-bit codes, one `u16` per sample.
#[derive(Clone)]
struct Planes {
    width: u32,
    height: u32,
    /// Chroma width; height is always `height` for 4:2:2 and 4:4:4.
    chroma_width: u32,
    chroma_height: u32,
    y: Vec<u16>,
    cb: Vec<u16>,
    cr: Vec<u16>,
}

impl Planes {
    fn new(width: u32, height: u32, chroma_width: u32, chroma_height: u32) -> Self {
        Self {
            width,
            height,
            chroma_width,
            chroma_height,
            y: vec![0; (width * height) as usize],
            cb: vec![0; (chroma_width * chroma_height) as usize],
            cr: vec![0; (chroma_width * chroma_height) as usize],
        }
    }

    /// Write as planar samples, 16-bit little-endian (`depth > 8`) or one
    /// byte per sample (`depth == 8`, codes shifted down by 2).
    fn write(&self, path: &Path, depth: u32) {
        let mut out = Vec::new();
        for plane in [&self.y, &self.cb, &self.cr] {
            for &v in plane {
                if depth > 8 {
                    out.extend_from_slice(&v.to_le_bytes());
                } else {
                    out.push((v >> 2) as u8);
                }
            }
        }
        fs::write(path, out).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    }

    fn read(path: &Path, width: u32, height: u32, chroma_width: u32, chroma_height: u32, depth: u32) -> Self {
        let raw = fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let bps = if depth > 8 { 2 } else { 1 };
        let luma = (width * height) as usize;
        let chroma = (chroma_width * chroma_height) as usize;
        assert_eq!(
            raw.len(),
            (luma + 2 * chroma) * bps,
            "{}: unexpected size for {width}x{height} {depth}-bit",
            path.display()
        );
        let take = |off: usize, n: usize| -> Vec<u16> {
            (0..n)
                .map(|i| {
                    if depth > 8 {
                        u16::from_le_bytes([raw[(off + i) * 2], raw[(off + i) * 2 + 1]])
                    } else {
                        // 8-bit back to the 10-bit domain: replicate the top
                        // two bits into the low ones, which is what any sane
                        // widening does and is fairer to the 8-bit path than
                        // a bare shift.
                        let b = raw[off + i] as u16;
                        (b << 2) | (b >> 6)
                    }
                })
                .collect()
        };
        Self {
            width,
            height,
            chroma_width,
            chroma_height,
            y: take(0, luma),
            cb: take(luma, chroma),
            cr: take(luma + chroma, chroma),
        }
    }
}

// --- chroma resampling ----------------------------------------------------
//
// Siting matters and is stated rather than assumed: ST 2110-20 4:2:2 is
// left-sited, so chroma sample n sits on luma 2n. The 4:4:4 upsample below
// therefore copies the even columns and interpolates the odd ones, and the
// return trip takes the even columns back. That pair is *exactly*
// invertible, so a 4:4:4 round trip costs nothing but the codec's own
// error — which is what makes 4:4:4 the honest comparison point.
//
// 4:2:0 is not invertible in the same way: the vertical decimation throws
// half the chroma lines away for good. The pair used here (two-tap average
// down, linear interpolation up) is a reasonable implementation of an
// unavoidable loss, and the PSNR it produces with the codec switched off
// is reported separately as the floor.

fn up_422_to_444(src: &Planes) -> Planes {
    let mut out = Planes::new(src.width, src.height, src.width, src.height);
    out.y.copy_from_slice(&src.y);
    for (dst, plane) in [(&mut out.cb, &src.cb), (&mut out.cr, &src.cr)] {
        for row in 0..src.height as usize {
            let s = row * src.chroma_width as usize;
            let d = row * src.width as usize;
            for x in 0..src.chroma_width as usize {
                let a = plane[s + x];
                let b = plane[s + (x + 1).min(src.chroma_width as usize - 1)];
                dst[d + 2 * x] = a;
                dst[d + 2 * x + 1] = ((a as u32 + b as u32 + 1) / 2) as u16;
            }
        }
    }
    out
}

fn down_444_to_422(src: &Planes) -> Planes {
    let mut out = Planes::new(src.width, src.height, src.width / 2, src.height);
    out.y.copy_from_slice(&src.y);
    for (dst, plane) in [(&mut out.cb, &src.cb), (&mut out.cr, &src.cr)] {
        for row in 0..src.height as usize {
            let s = row * src.width as usize;
            let d = row * (src.width / 2) as usize;
            for x in 0..(src.width / 2) as usize {
                dst[d + x] = plane[s + 2 * x];
            }
        }
    }
    out
}

fn down_422_to_420(src: &Planes) -> Planes {
    let cw = src.chroma_width;
    let ch = src.height / 2;
    let mut out = Planes::new(src.width, src.height, cw, ch);
    out.y.copy_from_slice(&src.y);
    for (dst, plane) in [(&mut out.cb, &src.cb), (&mut out.cr, &src.cr)] {
        for row in 0..ch as usize {
            for x in 0..cw as usize {
                let a = plane[(2 * row) * cw as usize + x] as u32;
                let b = plane[(2 * row + 1) * cw as usize + x] as u32;
                dst[row * cw as usize + x] = ((a + b + 1) / 2) as u16;
            }
        }
    }
    out
}

fn up_420_to_422(src: &Planes) -> Planes {
    let cw = src.chroma_width;
    let mut out = Planes::new(src.width, src.height, cw, src.height);
    out.y.copy_from_slice(&src.y);
    for (dst, plane) in [(&mut out.cb, &src.cb), (&mut out.cr, &src.cr)] {
        for row in 0..src.height as usize {
            // Half-pel phase: output row r sits between source rows
            // (r-1)/2 and (r+1)/2 for a centre-sited 4:2:0 chroma.
            let f = (row as f32 - 0.5) / 2.0;
            let lo = f.floor().max(0.0) as usize;
            let hi = (lo + 1).min(src.chroma_height as usize - 1);
            let t = (f - f.floor()).clamp(0.0, 1.0);
            for x in 0..cw as usize {
                let a = plane[lo * cw as usize + x] as f32;
                let b = plane[hi * cw as usize + x] as f32;
                dst[row * cw as usize + x] = (a + (b - a) * t).round() as u16;
            }
        }
    }
    out
}

// --- pattern rendering ----------------------------------------------------

/// Render one frame of a pattern through the generator's own code path and
/// unpack the ST 2110-20 pixel groups into planes.
fn render(pattern: &Pattern, tick: u64) -> Planes {
    let per_row = (W / 2) as usize;
    let row_bytes = per_row * pgroup::PGROUP_BYTES;
    let mut frame = vec![0u8; row_bytes * H as usize];
    let mut cache = patterns::FrameCache::new(pattern, W, H);
    let ctx = FrameContext {
        tick,
        elapsed: Duration::from_millis(tick * 16),
        moving: true,
        overlay: None,
    };
    patterns::render_frame(pattern, &mut frame, &ctx, &mut cache);

    let mut out = Planes::new(W, H, W / 2, H);
    let mut groups = vec![PixelGroup::default(); per_row];
    for row in 0..H as usize {
        let at = row * row_bytes;
        pgroup::unpack(&frame[at..at + row_bytes], &mut groups).expect("packed by us");
        for (x, g) in groups.iter().enumerate() {
            out.y[row * W as usize + 2 * x] = g.y0;
            out.y[row * W as usize + 2 * x + 1] = g.y1;
            out.cb[row * (W / 2) as usize + x] = g.cb;
            out.cr[row * (W / 2) as usize + x] = g.cr;
        }
    }
    out
}

/// The Blackmagic IP10 sample clip: 1920x1080, planar 4:2:2, 10-bit codes
/// right-justified in 16-bit words, luma then Cb then Cr. Verified by
/// inspection (luma 64..941, chroma 344..778, row correlation at stride
/// 1920) rather than taken on trust.
fn read_ducks(path: &Path) -> Planes {
    Planes::read(path, W, H, W / 2, H, 10)
}

// --- quality --------------------------------------------------------------

struct Quality {
    psnr_y: f64,
    psnr_cb: f64,
    psnr_cr: f64,
    max_err_y: u16,
    max_err_c: u16,
}

fn psnr(a: &[u16], b: &[u16]) -> (f64, u16) {
    assert_eq!(a.len(), b.len());
    let mut sse = 0f64;
    let mut max = 0u16;
    for (&x, &y) in a.iter().zip(b) {
        let d = (x as i32 - y as i32).unsigned_abs() as u16;
        if d > max {
            max = d;
        }
        sse += (d as f64) * (d as f64);
    }
    let mse = sse / a.len() as f64;
    let psnr = if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (1023.0f64 * 1023.0 / mse).log10()
    };
    (psnr, max)
}

fn compare(orig: &Planes, got: &Planes) -> Quality {
    let (psnr_y, my) = psnr(&orig.y, &got.y);
    let (psnr_cb, mb) = psnr(&orig.cb, &got.cb);
    let (psnr_cr, mr) = psnr(&orig.cr, &got.cr);
    Quality {
        psnr_y,
        psnr_cb,
        psnr_cr,
        max_err_y: my,
        max_err_c: mb.max(mr),
    }
}

// --- PNG ------------------------------------------------------------------

fn to_rgb8(p: &Planes, crop: Option<(u32, u32, u32, u32)>, zoom: u32) -> (Vec<u8>, u32, u32) {
    let (cx, cy, cw, ch) = crop.unwrap_or((0, 0, p.width, p.height));
    let zoom = zoom.max(1);
    let (ow, oh) = (cw * zoom, ch * zoom);
    let mut rgb = vec![0u8; (ow * oh * 3) as usize];
    for y in 0..ch {
        for x in 0..cw {
            let sx = cx + x;
            let sy = cy + y;
            let yv = p.y[(sy * p.width + sx) as usize] as f32;
            let ci = (sy.min(p.chroma_height - 1) * p.chroma_width
                + (sx * p.chroma_width / p.width).min(p.chroma_width - 1)) as usize;
            let cb = p.cb[ci] as f32;
            let cr = p.cr[ci] as f32;
            // BT.709 narrow-range, matching st2110-core's convert module.
            let yl = (yv - 64.0) / 876.0;
            let u = (cb - 512.0) / 896.0;
            let v = (cr - 512.0) / 896.0;
            let r = yl + 1.5748 * v;
            let g = yl - 0.1873 * u - 0.4681 * v;
            let b = yl + 1.8556 * u;
            let px = [r, g, b].map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8);
            for zy in 0..zoom {
                for zx in 0..zoom {
                    let o = (((y * zoom + zy) * ow) + x * zoom + zx) as usize * 3;
                    rgb[o..o + 3].copy_from_slice(&px);
                }
            }
        }
    }
    (rgb, ow, oh)
}

fn write_png(path: &Path, rgb: &[u8], w: u32, h: u32) {
    let file = fs::File::create(path).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(rgb).unwrap();
}

// --- CLI ------------------------------------------------------------------

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).map(|i| args[i + 1].clone())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("gen") => cmd_gen(&args),
        Some("psnr") => cmd_psnr(&args),
        Some("png") => cmd_png(&args),
        _ => {
            eprintln!("usage: c01-frames gen|psnr|png ...");
            std::process::exit(2);
        }
    }
}

fn patterns_to_render() -> Vec<(&'static str, Pattern)> {
    let signal = sync_test::SyncSignal::new(
        &st2110_core::audio::AudioFormat::new(st2110_core::audio::SampleFormat::L24, 48_000, 2)
            .expect("48k stereo L24 is a legal 2110-30 format"),
        60,
        sync_test::DEFAULT_PERIOD_MS,
        sync_test::DEFAULT_PER_BAR,
        sync_test::DEFAULT_BLIP_MS,
        sync_test::DEFAULT_FREQ_HZ,
        sync_test::DEFAULT_ACCENT_FREQ_HZ,
        tone::DEFAULT_AMPLITUDE,
    )
    .expect("the generator's own defaults are legal");
    let sync = sync_test::SyncTest::new(signal, W, H, true)
        .expect("the bouncing-ball variant fits a 1080p raster");

    vec![
        ("bars100", Pattern::bars(100, W)),
        ("bars75", Pattern::bars(75, W)),
        ("gradient", Pattern::gradient(W)),
        ("grid", Pattern::grid(W, 64, 2)),
        ("synctest", Pattern::sync_test(W, sync)),
    ]
}

fn cmd_gen(args: &[String]) {
    let out = PathBuf::from(arg(args, "--out").expect("--out DIR"));
    fs::create_dir_all(&out).unwrap();

    let mut sources: Vec<(String, Planes)> = patterns_to_render()
        .into_iter()
        .map(|(name, p)| (name.to_string(), render(&p, 7)))
        .collect();

    if let Some(ducks) = arg(args, "--ducks") {
        let path = PathBuf::from(ducks);
        if path.exists() {
            sources.push(("ducks".to_string(), read_ducks(&path)));
        } else {
            eprintln!("note: {} not found, skipping camera content", path.display());
        }
    }

    for (name, src) in &sources {
        // The wire format itself: what a LunaLux sender would put on the
        // network with no codec in the path.
        src.write(&out.join(format!("{name}.422.p16")), 10);

        let p444 = up_422_to_444(src);
        p444.write(&out.join(format!("{name}.444.p16")), 10);
        p444.write(&out.join(format!("{name}.444.p8")), 8);

        let p420 = down_422_to_420(src);
        p420.write(&out.join(format!("{name}.420.p16")), 10);
        p420.write(&out.join(format!("{name}.420.p8")), 8);

        // The conversion floor: what each sampling costs with the codec
        // switched off entirely. Anything the codec does is on top of this.
        let back444 = down_444_to_422(&p444);
        let back420 = up_420_to_422(&p420);
        let q444 = compare(src, &back444);
        let q420 = compare(src, &back420);
        println!(
            "floor,{name},444,{:.2},{:.2},{:.2},{},{}",
            q444.psnr_y, q444.psnr_cb, q444.psnr_cr, q444.max_err_y, q444.max_err_c
        );
        println!(
            "floor,{name},420,{:.2},{:.2},{:.2},{},{}",
            q420.psnr_y, q420.psnr_cb, q420.psnr_cr, q420.max_err_y, q420.max_err_c
        );

        // The 8-bit floor, measured the same way: 10-bit codes truncated to
        // 8 and widened back, no codec involved.
        let eight = out.join(format!("{name}.444.p8"));
        let re8 = Planes::read(&eight, W, H, W, H, 8);
        let q8 = compare(src, &down_444_to_422(&re8));
        println!(
            "floor8,{name},444,{:.2},{:.2},{:.2},{},{}",
            q8.psnr_y, q8.psnr_cb, q8.psnr_cr, q8.max_err_y, q8.max_err_c
        );
    }
}

fn cmd_psnr(args: &[String]) {
    let orig = PathBuf::from(arg(args, "--orig").expect("--orig FILE (.422.p16)"));
    let got = PathBuf::from(arg(args, "--decoded").expect("--decoded FILE"));
    let is444 = arg(args, "--chroma").as_deref() != Some("420");
    let depth: u32 = arg(args, "--depth").map_or(8, |d| d.parse().unwrap());
    let label = arg(args, "--label").unwrap_or_else(|| "?".into());

    let src = Planes::read(&orig, W, H, W / 2, H, 10);
    let decoded = if is444 {
        Planes::read(&got, W, H, W, H, depth)
    } else {
        Planes::read(&got, W, H, W / 2, H / 2, depth)
    };
    let back = if is444 {
        down_444_to_422(&decoded)
    } else {
        up_420_to_422(&decoded)
    };
    let q = compare(&src, &back);
    println!(
        "{label},{:.2},{:.2},{:.2},{},{}",
        q.psnr_y, q.psnr_cb, q.psnr_cr, q.max_err_y, q.max_err_c
    );
}

fn cmd_png(args: &[String]) {
    let src = PathBuf::from(arg(args, "--in").expect("--in FILE"));
    let out = PathBuf::from(arg(args, "--out").expect("--out FILE.png"));
    let chroma = arg(args, "--chroma").unwrap_or_else(|| "422".into());
    let depth: u32 = arg(args, "--depth").map_or(10, |d| d.parse().unwrap());
    let zoom: u32 = arg(args, "--zoom").map_or(1, |z| z.parse().unwrap());
    let crop = arg(args, "--crop").map(|c| {
        let v: Vec<u32> = c.split(',').map(|s| s.parse().unwrap()).collect();
        (v[0], v[1], v[2], v[3])
    });

    let p = match chroma.as_str() {
        "444" => Planes::read(&src, W, H, W, H, depth),
        "420" => Planes::read(&src, W, H, W / 2, H / 2, depth),
        _ => Planes::read(&src, W, H, W / 2, H, depth),
    };
    let (rgb, w, h) = to_rgb8(&p, crop, zoom);
    write_png(&out, &rgb, w, h);
}
