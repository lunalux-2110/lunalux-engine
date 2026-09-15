//! The composed wall, on its way out as its own stream.
//!
//! This module is the *render thread's* half of MV-02: it composes, waits
//! for the GPU, and hands frames over. It knows nothing about codecs, SDP,
//! NMOS or IS-05 — [`WallSink`] is the whole of what it asks of whoever
//! wants the wall, and `lunalux-multiview` implements that over a
//! `lunalux_stream::CodedSender`. Keeping the trait this thin is what
//! keeps app-family invariant 2 true one layer up: the producer side stays
//! dumb, and "the producer" here is a window.
//!
//! # Why a frame is not submitted the moment it is composed
//!
//! `record` writes GPU commands; it does not run them. Submitting the
//! frame to the encoder right after recording would hand a plugin a
//! surface the compositor had not finished writing — a torn wall, at a
//! rate depending on how busy the GPU was, which is the worst kind of bug
//! to have. So a composed frame joins [`InFlight`] and is handed over from
//! the completion callback's flag on a later pass, in submission order.
//!
//! The cost is one frame of latency and it is worth naming rather than
//! hiding: the wall a receiver sees is the wall the window drew one pass
//! ago. The alternative — blocking the render thread on `poll(Wait)` —
//! would stall the picture to save that frame, which on this thread is
//! precisely the trade P-02 was written to refuse.
//!
//! # What "compose ms" means here
//!
//! The compose pass is submitted in a command buffer of its own, ahead of
//! the window's draw, and timed from submission to completion. That is an
//! honest end-to-end number for "how long from asking for the wall to
//! having it" and it is *not* pure shader time: a GPU already busy with
//! the previous pass shows up in it. Naming what it measures is the point
//! — a figure labelled "compose" that quietly excluded queue time would
//! be the more flattering number and the less useful one.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_stream::PlanarFrame;

use crate::compose::{ComposeError, TileSource, WallCompositor};

/// Where a composed wall goes, and whether it wants one right now.
///
/// Implemented by the tool that owns the sender, so that this crate never
/// has to know what a codec is.
pub trait WallSink: Send {
    /// The raster to compose at. Fixed for the sink's life — a 2110 flow's
    /// raster does not change because a window was resized.
    fn raster(&self) -> (u32, u32);

    /// How many distinct frame-pool slots exist, so the compositor can
    /// size its table of imported textures once.
    fn slots(&self) -> usize;

    /// Per-plane samples and rows of a frame, for the texture import.
    fn plane_geometry(&self) -> ([usize; 3], [u32; 3]);

    /// Take a frame to compose into, or `None` when every one is out —
    /// which means the encoder is behind and this pass should skip rather
    /// than wait.
    fn acquire(&self) -> Option<PlanarFrame>;

    /// Hand a finished wall over.
    fn submit(&self, frame: PlanarFrame);

    /// Whether the sink wants frames at all.
    ///
    /// **This is where IS-05 lands.** A controller disabling the sender
    /// makes this false, and then nothing is composed — not composed and
    /// thrown away, not encoded and dropped at the socket. A disabled
    /// re-send costs this machine nothing, which is what "disable stops
    /// the transmission" has to mean on a path where composing is the
    /// expensive part.
    fn wants_frames(&self) -> bool;
}

/// A wall handed to the GPU and not yet handed to the encoder.
struct InFlight {
    frame: Option<PlanarFrame>,
    done: Arc<AtomicBool>,
    submitted: Instant,
}

/// What the re-send did, for the panel.
#[derive(Debug, Clone, Copy, Default)]
pub struct ComposeStats {
    /// Walls composed and handed over.
    pub frames: u64,
    /// Passes that found no free frame — the encoder was behind.
    pub skipped_no_frame: u64,
    /// Passes where composing itself failed. Any non-zero value here is
    /// news; it means the wall stopped and the reason is in the log.
    pub failed: u64,
    total: Duration,
    worst: Duration,
}

impl ComposeStats {
    /// Mean compose time over the run, in milliseconds.
    pub fn mean_ms(&self) -> f64 {
        match self.frames {
            0 => 0.0,
            n => self.total.as_secs_f64() * 1000.0 / n as f64,
        }
    }

    /// Worst single compose, in milliseconds.
    pub fn worst_ms(&self) -> f64 {
        self.worst.as_secs_f64() * 1000.0
    }

    /// The panel line: what composing the wall cost.
    pub fn line(&self) -> String {
        format!(
            "compose {:.3} ms mean / {:.3} worst over {} frames ({} skipped, {} failed)",
            self.mean_ms(),
            self.worst_ms(),
            self.frames,
            self.skipped_no_frame,
            self.failed
        )
    }
}

/// The render thread's re-send: a compositor, a sink, and the frames
/// between them.
pub struct Resend {
    sink: Box<dyn WallSink>,
    compositor: WallCompositor,
    /// Which pool slots have had their surfaces imported.
    bound: Vec<bool>,
    in_flight: VecDeque<InFlight>,
    stats: ComposeStats,
    /// Said once, so a wall that cannot compose does not fill the log at
    /// sixty lines a second.
    complained: bool,
}

impl Resend {
    /// Build the compositor this sink needs.
    pub fn new(
        device: &wgpu::Device,
        sink: Box<dyn WallSink>,
        streams: usize,
    ) -> Result<Self, ComposeError> {
        let (width, height) = sink.raster();
        let slots = sink.slots();
        let compositor = WallCompositor::new(device, width, height, slots, streams)?;
        Ok(Self {
            sink,
            compositor,
            bound: vec![false; slots],
            in_flight: VecDeque::with_capacity(slots),
            stats: ComposeStats::default(),
            complained: false,
        })
    }

    /// The raster the wall is composed at.
    pub fn raster(&self) -> (u32, u32) {
        self.sink.raster()
    }

    /// Counters as of now.
    pub fn stats(&self) -> ComposeStats {
        self.stats
    }

    /// A tile's source buffer was replaced; drop bind groups naming it.
    pub fn invalidate(&mut self, stream: usize) {
        self.compositor.invalidate(stream);
    }

    /// A different set of streams is being shown.
    pub fn rebind(&mut self, device: &wgpu::Device, streams: usize) {
        self.compositor.invalidate_all(device, streams);
    }

    /// Compose one wall and, if an earlier one has finished on the GPU,
    /// hand it to the sink.
    ///
    /// Called once per render pass, before the window's own draw so that
    /// the compose is at the head of the queue rather than behind a
    /// present.
    #[cfg(target_os = "macos")]
    pub fn pass(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, tiles: &[TileSource<'_>]) {
        // Deliver first: a frame that finished during the last pass should
        // reach the encoder now rather than waiting for this one's work.
        self.deliver();

        if !self.sink.wants_frames() {
            // Disabled over IS-05. Let go of anything still held so the
            // pool is not kept half-empty by a sender that is not sending.
            self.in_flight.clear();
            return;
        }

        let Some(frame) = self.sink.acquire() else {
            self.stats.skipped_no_frame += 1;
            return;
        };
        let slot = frame.slot();

        if !self.bound.get(slot).copied().unwrap_or(false) {
            let Some(handles) = frame.surface_handles() else {
                // Host planes. Not a slow path to take quietly — a wall
                // composed through host memory is the staging this whole
                // brief exists to avoid, and the tool refuses to start a
                // re-send that would do it. Reaching here means something
                // changed underneath that check.
                self.complain(
                    "the wall's frames are host buffers, not surfaces — nothing composed",
                );
                self.stats.failed += 1;
                return;
            };
            let (samples, rows) = self.sink.plane_geometry();
            // SAFETY: the handles belong to `frame`, whose pool the sink
            // keeps alive for as long as this `Resend` exists.
            match unsafe {
                self.compositor
                    .bind_slot(device, slot, handles, samples, rows)
            } {
                Ok(()) => {
                    if slot >= self.bound.len() {
                        self.bound.resize(slot + 1, false);
                    }
                    self.bound[slot] = true;
                }
                Err(e) => {
                    self.complain(&format!("the wall's planes could not be imported: {e}"));
                    self.stats.failed += 1;
                    return;
                }
            }
        }

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("compose wall"),
        });
        if let Err(e) = self
            .compositor
            .record(device, queue, &mut encoder, slot, tiles)
        {
            self.complain(&format!("the wall could not be composed: {e}"));
            self.stats.failed += 1;
            return;
        }

        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        queue.submit([encoder.finish()]);
        queue.on_submitted_work_done(move || flag.store(true, Ordering::Release));
        self.in_flight.push_back(InFlight {
            frame: Some(frame),
            done,
            submitted: Instant::now(),
        });
    }

    /// Hand over every wall the GPU has finished with, oldest first.
    ///
    /// In order, because the callbacks fire in submission order and a
    /// receiver should see the walls in the order they were drawn. A frame
    /// whose predecessor is not done stays where it is rather than
    /// overtaking it.
    fn deliver(&mut self) {
        while self
            .in_flight
            .front()
            .is_some_and(|entry| entry.done.load(Ordering::Acquire))
        {
            let mut entry = self.in_flight.pop_front().expect("just checked");
            let Some(frame) = entry.frame.take() else {
                continue;
            };
            let took = entry.submitted.elapsed();
            self.stats.frames += 1;
            self.stats.total += took;
            self.stats.worst = self.stats.worst.max(took);
            self.sink.submit(frame);
        }
    }

    fn complain(&mut self, what: &str) {
        if !self.complained {
            self.complained = true;
            lunalux_log::say!("lunalux-multiview: {what}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_line_reads_as_a_measurement_even_before_a_frame() {
        // A zero-frame run must not divide by zero, and must say plainly
        // that it composed nothing rather than printing NaN at an
        // operator.
        let stats = ComposeStats::default();
        assert_eq!(stats.mean_ms(), 0.0);
        assert!(stats.line().contains("over 0 frames"), "{}", stats.line());
    }

    #[test]
    fn mean_and_worst_are_reported_separately() {
        let mut stats = ComposeStats {
            frames: 2,
            ..Default::default()
        };
        stats.total = Duration::from_micros(3000);
        stats.worst = Duration::from_micros(2500);
        assert!((stats.mean_ms() - 1.5).abs() < 1e-9);
        assert!((stats.worst_ms() - 2.5).abs() < 1e-9);
    }
}
