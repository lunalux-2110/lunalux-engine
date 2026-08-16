//! `probe dump --png <dir> <file.pcap>`: reassembles each stream's frames
//! (ext-seq ordered `Depacketizer` placement), converts YCbCr 4:2:2 10-bit
//! to RGB8 via [`st2110_core::convert`], and writes one PNG per frame.
//! Incomplete frames (no packet in the group carried the RTP marker bit —
//! usually because the capture ended or packets were lost) are still
//! written, flagged in the filename, so a capture doesn't need to be
//! perfect to be useful for debugging.

use crate::analyze::{self, Analysis, PacketRecord, StreamKey};
use st2110_core::convert::{self, Rgb8};
use st2110_core::pgroup::{self, PixelGroup};
use st2110_core::scanline::{self, Depacketizer};
use st2110_core::srd;
use std::io::BufWriter;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DumpError {
    #[error("creating output directory {path}: {source}")]
    CreateDir {
        path: String,
        source: std::io::Error,
    },
    #[error("stream {dst_ip}:{dst_port} ssrc=0x{ssrc:08x}, frame {frame}: writing PNG: {reason}")]
    Write {
        dst_ip: std::net::Ipv4Addr,
        dst_port: u16,
        ssrc: u32,
        frame: usize,
        reason: String,
    },
}

/// Geometry override precedence: explicit CLI flags beat an `--sdp` file
/// beat per-stream SRD inference. `None` at every level means the stream is
/// skipped (reported on stderr, not a fatal error for the whole dump).
#[derive(Debug, Clone, Copy)]
pub struct GeometryOverride {
    pub width: Option<u32>,
    pub height: Option<u32>,
}

struct FrameGroup<'a> {
    timestamp: u32,
    complete: bool,
    packets: Vec<&'a PacketRecord<'a>>,
}

/// Groups a stream's packets into frames: sorts by the combined 32-bit
/// ext-seq counter (packets whose payload doesn't parse as SRD are dropped
/// — they can't be placed anyway), then splits into runs of equal RTP
/// timestamp. A group is `complete` iff some packet in it carried `M=1`.
fn group_into_frames<'a>(packets: &'a [PacketRecord<'a>]) -> Vec<FrameGroup<'a>> {
    let mut ordered: Vec<(u32, &PacketRecord)> = packets
        .iter()
        .filter_map(|p| analyze::ext_seq(p).map(|seq| (seq, p)))
        .collect();
    ordered.sort_by_key(|(seq, _)| *seq);

    let mut groups: Vec<FrameGroup> = Vec::new();
    for (_, p) in ordered {
        match groups.last_mut() {
            Some(g) if g.timestamp == p.rtp.timestamp => {
                g.complete |= p.rtp.marker;
                g.packets.push(p);
            }
            _ => groups.push(FrameGroup {
                timestamp: p.rtp.timestamp,
                complete: p.rtp.marker,
                packets: vec![p],
            }),
        }
    }
    groups
}

fn resolve_geometry(
    over: GeometryOverride,
    sdp: Option<(u32, u32)>,
    packets: &[PacketRecord],
) -> Option<(u32, u32)> {
    let inferred = analyze::infer_geometry(packets).map(|g| (g.width, g.height));
    let width = over.width.or(sdp.map(|s| s.0)).or(inferred.map(|i| i.0))?;
    let height = over.height.or(sdp.map(|s| s.1)).or(inferred.map(|i| i.1))?;
    Some((width, height))
}

/// Dumps every stream with resolvable geometry to `<out_dir>/*.png`.
/// Returns `(dst_ip, dst_port, ssrc, frames_written)` per dumped stream, in
/// stream order. Streams whose geometry can't be resolved are skipped and
/// reported on stderr rather than failing the whole run.
pub fn dump(
    analysis: &Analysis,
    out_dir: &Path,
    over: GeometryOverride,
    sdp: Option<(u32, u32)>,
) -> Result<Vec<(StreamKey, usize)>, DumpError> {
    std::fs::create_dir_all(out_dir).map_err(|source| DumpError::CreateDir {
        path: out_dir.display().to_string(),
        source,
    })?;

    let mut results = Vec::new();
    for (key, packets) in &analysis.streams {
        let Some((width, height)) = resolve_geometry(over, sdp, packets) else {
            eprintln!(
                "probe dump: skipping stream {}:{} ssrc=0x{:08x}: no geometry (no SRD packets and no --width/--height/--sdp)",
                key.dst_ip, key.dst_port, key.ssrc
            );
            continue;
        };
        let Ok(row_bytes) = scanline::row_bytes(width) else {
            eprintln!(
                "probe dump: skipping stream {}:{} ssrc=0x{:08x}: invalid width {width}",
                key.dst_ip, key.dst_port, key.ssrc
            );
            continue;
        };
        let Ok(depacketizer) = Depacketizer::new(width, height) else {
            eprintln!(
                "probe dump: skipping stream {}:{} ssrc=0x{:08x}: invalid geometry {width}x{height}",
                key.dst_ip, key.dst_port, key.ssrc
            );
            continue;
        };

        let groups = group_into_frames(packets);
        let mut frames_written = 0usize;
        for (frame_index, group) in groups.iter().enumerate() {
            let mut frame_buf = vec![0u8; row_bytes * height as usize];
            let mut placement_failed = false;
            for p in &group.packets {
                let Ok(parsed) = srd::parse(p.rtp_payload) else {
                    continue;
                };
                if depacketizer
                    .place(parsed.segments(), &mut frame_buf)
                    .is_err()
                {
                    placement_failed = true;
                }
            }
            let complete = group.complete && !placement_failed;

            let rgb = frame_to_rgb_bytes(&frame_buf, width, height, row_bytes);
            let filename = if complete {
                format!(
                    "{}-{}-ssrc{:08x}_frame{:04}.png",
                    key.dst_ip, key.dst_port, key.ssrc, frame_index
                )
            } else {
                format!(
                    "{}-{}-ssrc{:08x}_frame{:04}_incomplete.png",
                    key.dst_ip, key.dst_port, key.ssrc, frame_index
                )
            };
            let path = out_dir.join(&filename);
            write_png(&path, width, height, &rgb).map_err(|reason| DumpError::Write {
                dst_ip: key.dst_ip,
                dst_port: key.dst_port,
                ssrc: key.ssrc,
                frame: frame_index,
                reason,
            })?;
            frames_written += 1;
        }
        results.push((*key, frames_written));
    }
    Ok(results)
}

fn frame_to_rgb_bytes(frame: &[u8], width: u32, height: u32, row_bytes: usize) -> Vec<u8> {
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

fn write_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgb).map_err(|e| e.to_string())?;
    Ok(())
}
