//! `--snapshot`: write out exactly what the window is showing.
//!
//! The viewer's whole claim is "a 2110 stream reaches the screen, converted
//! on the GPU, correct". A checked-in test proves the *conversion* — the
//! unpacked texture matches `st2110_core::convert` byte for byte. What no
//! test can prove is the last hop: that the unpacked texture is what
//! actually ends up on the swapchain, the right way up, the right shape,
//! not stretched or colour-shifted by a surface format.
//!
//! So this copies the swapchain texture itself, after the blit and the
//! overlay have been drawn into it, and writes it as a PNG. The file is
//! evidence in the same sense a screenshot is, except the tool can produce
//! it on a machine where nothing is allowed to screenshot — which is how
//! the M3 demo ends up in a session log rather than in a claim.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::gpu;

/// Alignment `copy_texture_to_buffer` requires of each row.
const COPY_ROW_ALIGNMENT: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

/// A pending or completed snapshot request.
#[derive(Debug)]
pub struct Snapshot {
    path: PathBuf,
    /// Not before this instant, so the captured overlay has settled: the
    /// rate meters need a full second of history before they show a number
    /// instead of dashes, and the picture needs to be a real frame rather
    /// than the black the window opens with.
    ///
    /// A wall-clock warm-up rather than a redraw count on purpose. Redraws
    /// are not a reliable unit of time here — an occluded window redraws
    /// far more slowly than a visible one — so counting them would fire the
    /// snapshot at wildly different points depending on whether anything
    /// happened to be in front of the window.
    not_before: Instant,
    taken: bool,
}

impl Snapshot {
    /// Request one snapshot to `path`, no sooner than `warmup` from now.
    pub fn new(path: PathBuf, warmup: Duration) -> Self {
        Self {
            path,
            not_before: Instant::now() + warmup,
            taken: false,
        }
    }

    /// Whether this redraw should be captured.
    pub fn due(&mut self, has_picture: bool) -> bool {
        !self.taken && has_picture && Instant::now() >= self.not_before
    }

    /// Ask for another snapshot to the same path (the `s` key).
    pub fn retrigger(&mut self) {
        self.taken = false;
        self.not_before = Instant::now();
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn mark_taken(&mut self) {
        self.taken = true;
    }
}

/// A copy of a rendered surface texture, in flight or ready to write.
pub struct Capture {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    padded_row: u32,
    format: wgpu::TextureFormat,
}

/// Record a copy of `texture` into a fresh readback buffer. Call before
/// submitting the encoder that drew it.
pub fn record(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    texture: &wgpu::Texture,
) -> Capture {
    let (width, height) = (texture.width(), texture.height());
    let padded_row = (width * 4).next_multiple_of(COPY_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("viewer snapshot"),
        size: (padded_row as u64) * height as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    Capture {
        buffer,
        width,
        height,
        padded_row,
        format: texture.format(),
    }
}

/// Map the captured buffer and write it out as an 8-bit RGB PNG.
pub fn write_png(device: &wgpu::Device, capture: &Capture, path: &Path) -> Result<(), String> {
    let png = encode_png(device, capture)?;
    std::fs::write(path, png).map_err(|e| format!("writing {}: {e}", path.display()))
}

/// Map the captured buffer and encode it as an 8-bit RGB PNG, in memory —
/// what a wall's page serves (MV-14: a headless wall's only picture).
pub fn encode_png(device: &wgpu::Device, capture: &Capture) -> Result<Vec<u8>, String> {
    capture
        .buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, |_| {});
    gpu::wait_for_gpu(device);
    let mapped = capture
        .buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| format!("mapping the snapshot buffer: {e}"))?;

    // Surface formats are 8-bit BGRA or RGBA; PNG wants RGB in that order.
    let bgra = matches!(
        capture.format,
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    );
    let mut rgb = Vec::with_capacity(capture.width as usize * capture.height as usize * 3);
    for row in 0..capture.height as usize {
        let start = row * capture.padded_row as usize;
        let line = &mapped[start..start + capture.width as usize * 4];
        for px in line.chunks_exact(4) {
            if bgra {
                rgb.extend_from_slice(&[px[2], px[1], px[0]]);
            } else {
                rgb.extend_from_slice(&[px[0], px[1], px[2]]);
            }
        }
    }
    drop(mapped);
    capture.buffer.unmap();

    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, capture.width, capture.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut w| w.write_image_data(&rgb))
        .map_err(|e| format!("encoding the snapshot: {e}"))?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_waits_for_its_warmup_and_a_picture_then_fires_once() {
        let mut snapshot = Snapshot::new(PathBuf::from("shot.png"), Duration::from_secs(3600));
        assert!(!snapshot.due(true), "the warm-up has not elapsed");

        let mut snapshot = Snapshot::new(PathBuf::from("shot.png"), Duration::ZERO);
        assert!(!snapshot.due(false), "and there must be something to show");
        assert!(snapshot.due(true), "now it is due");

        snapshot.mark_taken();
        assert!(!snapshot.due(true), "and not again");

        snapshot.retrigger();
        assert!(snapshot.due(true), "until asked for another");
    }
}
