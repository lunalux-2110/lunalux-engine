//! `--profile-upload`: what a frame costs to get onto the GPU, measured
//! rather than assumed.
//!
//! Research 06 listed the display upload path as item 3 of "unoptimised,
//! and nobody has looked": the viewer pushes a whole frame to the GPU every
//! frame — about 5 MB at 1080p and 20 MB at 4K — and no one had put a clock
//! on it. This module is that clock. It runs headless, so it needs no
//! window, no stream and no bench, and it answers three questions:
//!
//! 1. **What does the copy itself cost?** `Queue::write_buffer` is a memcpy
//!    into wgpu's staging ring. That is the number the viewer's overlay
//!    also reports live, per stream.
//! 2. **Would a persistent staging buffer be cheaper?** The named
//!    alternative: keep one `MAP_WRITE | COPY_SRC` buffer, write the frame
//!    into its mapping, and `copy_buffer_to_buffer` it across. It trades
//!    wgpu's ring for one allocation we own, and costs a map/unmap per
//!    frame.
//! 3. **What does the whole per-frame trip cost, GPU included?** Upload,
//!    unpack dispatch, submit, and wait for the GPU to finish — the only
//!    arm that includes shader time, and therefore the only one that says
//!    whether a frame fits in a frame period.
//!
//! Every arm is timed per frame and reported as mean/p50/p99/worst, because
//! the worst case is what drops a frame and a mean hides it.

use std::time::{Duration, Instant};

use crate::gpu::{self, GpuContext};
use crate::unpack::Unpacker;

/// Geometries profiled when none are named: the format this project runs
/// on the bench today, and the one research 06 says is next.
pub const DEFAULT_GEOMETRIES: [(u32, u32); 2] = [(1920, 1080), (3840, 2160)];

/// Frames per arm. Enough for a stable p99 without turning a profile into
/// a soak — at 1080p the whole run is well under a second of GPU work.
const FRAMES: usize = 240;

/// Frames run before the clock starts, so the first-touch cost of an
/// allocation is not charged to the measurement.
const WARMUP: usize = 30;

/// One arm's per-frame timings.
struct Timings {
    label: &'static str,
    samples: Vec<Duration>,
}

impl Timings {
    fn new(label: &'static str) -> Self {
        Self {
            label,
            samples: Vec::with_capacity(FRAMES),
        }
    }

    fn sorted_ns(&self) -> Vec<u64> {
        let mut ns: Vec<u64> = self.samples.iter().map(|d| d.as_nanos() as u64).collect();
        ns.sort_unstable();
        ns
    }

    /// One line: mean, p50, p99, worst, and what that means as a
    /// throughput and as a share of a 60 fps frame period.
    fn report(&self, frame_bytes: usize) -> String {
        if self.samples.is_empty() {
            return format!("  {:<28} no samples", self.label);
        }
        let sorted = self.sorted_ns();
        let mean = sorted.iter().sum::<u64>() as f64 / sorted.len() as f64;
        let p50 = sorted[sorted.len() / 2] as f64;
        let p99 = sorted[(sorted.len() * 99 / 100).min(sorted.len() - 1)] as f64;
        let worst = *sorted.last().expect("non-empty") as f64;
        let gigabytes_per_second = frame_bytes as f64 / mean;
        let share = mean / FRAME_PERIOD_60.as_nanos() as f64 * 100.0;
        format!(
            "  {:<28} mean {:6.2} ms  p50 {:6.2}  p99 {:6.2}  worst {:6.2}   \
             {:5.2} GB/s  {:5.1}% of a 60 fps period",
            self.label,
            mean / 1e6,
            p50 / 1e6,
            p99 / 1e6,
            worst / 1e6,
            gigabytes_per_second,
            share,
        )
    }
}

/// The budget every figure above is measured against.
const FRAME_PERIOD_60: Duration = Duration::from_nanos(16_666_667);

/// Profile the upload path at each geometry and print what it found.
pub fn run(geometries: &[(u32, u32)]) -> Result<(), String> {
    let gpu = GpuContext::headless().map_err(|e| e.to_string())?;
    println!("viewer-dev upload profile on {}", gpu.describe());
    println!(
        "{FRAMES} frames per arm after {WARMUP} warm-up frames; a 60 fps period is {:.2} ms\n",
        FRAME_PERIOD_60.as_secs_f64() * 1e3
    );

    for (width, height) in geometries {
        profile_geometry(&gpu, *width, *height)?;
    }
    Ok(())
}

fn profile_geometry(gpu: &GpuContext, width: u32, height: u32) -> Result<(), String> {
    let mut unpacker = Unpacker::new(&gpu.device, width, height).map_err(|e| e.to_string())?;
    let frame_bytes = unpacker.frame_bytes();
    // Any bytes will do: nothing here reads the pixels, and the cost of a
    // copy does not depend on what is in it.
    let frame = vec![0x55u8; frame_bytes];

    println!(
        "{width}x{height}  —  {:.2} MB per frame, {:.2} GB/s to sustain 60 fps",
        frame_bytes as f64 / 1e6,
        frame_bytes as f64 * 60.0 / 1e9,
    );

    // Arm 1: what the viewer does today.
    let mut write_buffer = Timings::new("write_buffer (today)");
    for index in 0..FRAMES + WARMUP {
        let started = Instant::now();
        unpacker
            .upload(&gpu.queue, &frame)
            .map_err(|e| e.to_string())?;
        let elapsed = started.elapsed();
        if index >= WARMUP {
            write_buffer.samples.push(elapsed);
        }
        // Submitting keeps the staging ring turning over; without it the
        // arm measures an ever-growing queue rather than a steady state.
        gpu.queue.submit([]);
    }
    gpu::wait_for_gpu(&gpu.device);

    // Arm 2: one staging buffer we own, mapped and rewritten per frame.
    let mut staging = Timings::new("persistent staging buffer");
    let staged = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("upload profile staging"),
        size: frame_bytes.next_multiple_of(4) as u64,
        usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let sink = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("upload profile sink"),
        size: frame_bytes.next_multiple_of(4) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    for index in 0..FRAMES + WARMUP {
        let started = Instant::now();
        staged.slice(..).map_async(wgpu::MapMode::Write, |_| {});
        gpu::wait_for_gpu(&gpu.device);
        {
            let mut mapping = staged
                .slice(..)
                .get_mapped_range_mut()
                .map_err(|e| format!("the staging buffer would not map for writing: {e}"))?;
            mapping.slice(..frame.len()).copy_from_slice(&frame);
        }
        staged.unmap();
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("upload profile staged copy"),
            });
        encoder.copy_buffer_to_buffer(&staged, 0, &sink, 0, Some(staged.size()));
        gpu.queue.submit([encoder.finish()]);
        let elapsed = started.elapsed();
        if index >= WARMUP {
            staging.samples.push(elapsed);
        }
    }
    gpu::wait_for_gpu(&gpu.device);

    // Arm 3: the whole trip, GPU work included.
    let mut whole = Timings::new("upload + unpack + GPU wait");
    for index in 0..FRAMES + WARMUP {
        let started = Instant::now();
        unpacker
            .upload(&gpu.queue, &frame)
            .map_err(|e| e.to_string())?;
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("upload profile unpack"),
            });
        unpacker.dispatch(&mut encoder);
        gpu.queue.submit([encoder.finish()]);
        gpu::wait_for_gpu(&gpu.device);
        let elapsed = started.elapsed();
        if index >= WARMUP {
            whole.samples.push(elapsed);
        }
    }

    for arm in [&write_buffer, &staging, &whole] {
        println!("{}", arm.report(frame_bytes));
    }
    println!();
    Ok(())
}

/// Parse a `WIDTHxHEIGHT` geometry, for `--profile-upload 3840x2160`.
pub fn parse_geometry(text: &str) -> Result<(u32, u32), String> {
    let (width, height) = text
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("{text:?} is not a WIDTHxHEIGHT geometry"))?;
    let width: u32 = width
        .trim()
        .parse()
        .map_err(|_| format!("{text:?}: {width:?} is not a width"))?;
    let height: u32 = height
        .trim()
        .parse()
        .map_err(|_| format!("{text:?}: {height:?} is not a height"))?;
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::parse_geometry;

    #[test]
    fn a_geometry_parses_either_way_round_the_x() {
        assert_eq!(parse_geometry("1920x1080"), Ok((1920, 1080)));
        assert_eq!(parse_geometry("3840X2160"), Ok((3840, 2160)));
    }

    #[test]
    fn a_geometry_that_is_not_one_says_so_rather_than_guessing() {
        assert!(parse_geometry("1080p").is_err());
        assert!(parse_geometry("1920").is_err());
        assert!(parse_geometry("1920x").is_err());
    }
}
