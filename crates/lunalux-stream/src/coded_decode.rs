//! A compressed receiver's decode, on a thread of its own (LX-10).
//!
//! ```text
//!   session thread ──▶ hand-off (whole frames of coded units) ──▶ decode thread ──▶ FrameSender
//!   (packets, units,        bounded; when full the oldest         Decoder, pool,
//!    loss accounting)       waiting frame is dropped, counted     pack, delivery
//! ```
//!
//! # Why the decoder left the session thread
//!
//! Until LX-10 the thread that drained the packet queue also ran the
//! decoder, and at the-brain's default GPU clocks a 4K PyroWave `finish` is
//! 2–6 ms of waiting on the GPU (LX-09's finding 7). One stream absorbs
//! that: `SCHED_FIFO` and the 4096-packet queue are deep enough. A
//! production core receiving many 4K streams, or a GPU busy with somebody
//! else's work, turns every such wait into packets the queue cannot hold —
//! LX-09 measured 3 357 lost while one window's Vulkan device came up. So
//! the session thread now only reassembles: it copies each coded unit as it
//! completes into the frame's own buffer and, when the frame closes, hands
//! the whole frame over. Nothing it does waits on a GPU.
//!
//! # What falling behind costs: a frame, never a packet
//!
//! The hand-off holds at most [`CodedReceiverConfig::frame_queue_capacity`]
//! frames waiting — the same depth the consumer's queue has, for the same
//! reason (a hiccup of a couple of frame periods costs nothing; a decoder
//! that is really behind shows the current picture, not a backlog). When it
//! is full the *oldest* waiting frame is dropped and counted in
//! `frames_dropped_decoder_behind`. Its packets were received and counted
//! like any others; only the picture is gone. That is newest-wins, exactly
//! as the frame queue downstream does it, and it leans on the same fact
//! MV-20's frame stride does: every codec this engine decodes is
//! intra-only, so the next frame decodes on its own.
//!
//! # Allocation
//!
//! The frame buffers are recycled, never freed: `depth + 2` of them exist
//! (one filling, one decoding, up to `depth` waiting), and a dropped frame's
//! buffer goes straight back to the free list. Each grows to the largest
//! frame it has held during the first frames of a stream and keeps that
//! capacity, so steady state allocates nothing. The one lock is taken twice
//! a frame, never per packet — the frame queue's own argument
//! (`queue`'s module docs) for why that is allowed here.
//!
//! # Warm before the first frame (LX-15)
//!
//! LX-10 measured every Vulkan decoder's first frame at 110–200 ms — its
//! pipelines are built and each GPU frame imported on first use — and 2–9
//! frames per tile passed the hand-off while it did. [`warm_up`] pays that
//! before the receiver's socket opens: one empty `finish` into every frame
//! the decoder will write. The ABI makes that call legal (a frame no packet
//! arrived for comes back filled deterministically), so it needs nothing
//! from the codec but the contract it already keeps.
//!
//! # Priority (LX-15)
//!
//! The decode thread asks for [`lunalux_net::reserve_decode_thread`]:
//! `SCHED_FIFO` 22 on Linux, below the session feeding it and above the
//! pacers; on macOS a reservation of [`decode_reservation`]'s size.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lunalux_codec_host::{CodecError, CodecFrameMut, Decoder};
use lunalux_timebase::{MediaTime, TimeBase};

use crate::coded_config::CodedReceiverConfig;
use crate::coded_stats::CodedSessionStats;
use crate::frame::{FrameBuf, FrameIntegrity, FramePool, VideoFrame};
use crate::gpu_frame::GpuVideoFrame;
use crate::planar_frame::PlanarFramePool;
use crate::planar_stage::PlanarStage;
use crate::queue::{self, FrameSender};

/// Where a finished frame goes.
pub(crate) enum Output {
    /// Packed into a pooled `FrameBuf` and sent as a [`VideoFrame`].
    Packed { pool: FramePool, tx: FrameSender },
    /// Decoded into GPU-resident planes and sent as a [`GpuVideoFrame`]
    /// (LX-09). The packed sender is held and never used, so a consumer of
    /// [`CodedReceiver::frames`](crate::CodedReceiver::frames) sees a live
    /// session with no packed frames rather than one that has ended.
    Gpu {
        pool: PlanarFramePool,
        tx: FrameSender<GpuVideoFrame>,
        _packed: FrameSender,
    },
}

/// What the session thread knew about a frame when it closed it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameFacts {
    pub(crate) rtp_time: u32,
    pub(crate) arrival: MediaTime,
    pub(crate) index: u64,
    /// Arrived whole, out of units that all arrived — before the decoder
    /// has had its say (see [`Decode::decode`]).
    pub(crate) clean: bool,
    pub(crate) missing: u32,
    pub(crate) at_teardown: bool,
}

/// One frame's coded units, copied off the unit assembler as each one
/// completed.
#[derive(Debug)]
pub(crate) struct CodedFrame {
    bytes: Vec<u8>,
    /// Where each unit ends in `bytes`.
    ends: Vec<usize>,
    facts: Option<FrameFacts>,
    closed_at: Instant,
}

impl CodedFrame {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            ends: Vec::new(),
            facts: None,
            closed_at: Instant::now(),
        }
    }

    /// Forget the units, keep the capacity.
    pub(crate) fn clear(&mut self) {
        self.bytes.clear();
        self.ends.clear();
        self.facts = None;
    }

    /// Copy one whole coded unit in.
    pub(crate) fn push_unit(&mut self, unit: &[u8]) {
        self.bytes.extend_from_slice(unit);
        self.ends.push(self.bytes.len());
    }

    /// The units, in the order they completed.
    fn units(&self) -> impl Iterator<Item = &[u8]> {
        let starts = std::iter::once(0).chain(self.ends.iter().copied());
        starts
            .zip(self.ends.iter().copied())
            .map(|(start, end)| &self.bytes[start..end])
    }
}

struct State {
    /// Closed frames not yet taken by the decode thread, oldest first.
    waiting: VecDeque<CodedFrame>,
    /// Buffers nobody holds.
    free: Vec<CodedFrame>,
    /// The session thread has stopped: decode what is waiting, then end.
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    depth: usize,
}

impl Shared {
    /// Poisoning ignored, as the frame queue ignores it: the data is a
    /// list of buffers, and there is no invariant a panic can leave
    /// half-applied that would make the next frame wrong.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Create a hand-off holding at most `depth` frames waiting.
pub(crate) fn handoff(depth: usize) -> (DecodeFeed, DecodeQueue) {
    let depth = depth.max(1);
    // One filling (held by the feed), one decoding, `depth` waiting.
    let free = (0..=depth).map(|_| CodedFrame::new()).collect();
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            waiting: VecDeque::with_capacity(depth + 1),
            free,
            closed: false,
        }),
        ready: Condvar::new(),
        depth,
    });
    (
        DecodeFeed {
            shared: Arc::clone(&shared),
            filling: CodedFrame::new(),
        },
        DecodeQueue { shared },
    )
}

/// The session thread's end: the frame being filled, and the way to hand
/// it over. Dropping it tells the decode thread no more frames are coming.
pub(crate) struct DecodeFeed {
    shared: Arc<Shared>,
    filling: CodedFrame,
}

impl DecodeFeed {
    /// The frame the session thread is copying units into.
    pub(crate) fn filling(&mut self) -> &mut CodedFrame {
        &mut self.filling
    }

    /// Hand the filled frame to the decode thread and start an empty one.
    /// Never blocks on the decoder. Returns `true` when a waiting frame
    /// had to be dropped to make room.
    pub(crate) fn submit(&mut self, facts: FrameFacts) -> bool {
        self.filling.facts = Some(facts);
        self.filling.closed_at = Instant::now();
        let mut state = self.shared.lock();
        let dropped = if state.waiting.len() >= self.shared.depth {
            let mut oldest = state.waiting.pop_front().expect("depth is at least one");
            oldest.clear();
            state.free.push(oldest);
            true
        } else {
            false
        };
        // There is always one: `depth + 2` buffers, of which at most one is
        // being decoded and at most `depth` are waiting — and one was just
        // freed if the waiting list was full.
        let next = state.free.pop().unwrap_or_else(CodedFrame::new);
        let full = std::mem::replace(&mut self.filling, next);
        state.waiting.push_back(full);
        drop(state);
        self.shared.ready.notify_one();
        dropped
    }
}

impl Drop for DecodeFeed {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.ready.notify_one();
    }
}

/// The decode thread's end.
pub(crate) struct DecodeQueue {
    shared: Arc<Shared>,
}

impl DecodeQueue {
    /// The oldest waiting frame, blocking until there is one; `None` once
    /// the feed is gone and nothing is left.
    fn take(&self) -> Option<CodedFrame> {
        let mut state = self.shared.lock();
        loop {
            if let Some(frame) = state.waiting.pop_front() {
                return Some(frame);
            }
            if state.closed {
                return None;
            }
            state = self
                .shared
                .ready
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn give_back(&self, mut frame: CodedFrame) {
        frame.clear();
        self.shared.lock().free.push(frame);
    }
}

/// Everything the decode thread owns.
pub(crate) struct Decode {
    pub(crate) decoder: Decoder,
    /// The planar frame the decoder writes into, allocated once.
    ///
    /// **Ruling 8**: pgroups never cross the codec boundary, so a decoder
    /// produces planar samples and this session packs them into the -20
    /// wire bytes every consumer downstream expects.
    pub(crate) stage: PlanarStage,
    pub(crate) output: Output,
    pub(crate) stats: Arc<CodedSessionStats>,
    pub(crate) config: CodedReceiverConfig,
    /// The engine's clock, which every frame's `arrival` is on: what a
    /// frame's `receive` time is read against as it is handed over.
    pub(crate) timebase: Arc<dyn TimeBase>,
}

/// Warm `decoder` before its socket opens (LX-15): one empty `finish` into
/// every frame it will write, so its first real frame costs an ordinary
/// decode. Returns how long it took.
///
/// **Every** frame, not one: on the GPU path each pool frame is a buffer
/// the plugin imports on first use and caches (the PyroWave Vulkan
/// plugin's import cache is keyed per buffer), so warming one frame would
/// leave the next few first frames cold. A packed receiver writes only its
/// stage, so that is the one it warms.
///
/// What an empty `finish` warms is the codec's business. PyroWave on
/// Vulkan decodes its empty decoder into a GPU frame through the same
/// pipelines as any other decode — exactly the warm-up wanted. Into host
/// planes, and on Metal, it writes its fill on the CPU and warms nothing
/// on the GPU; LX-10's stall was measured on the former, and it is cheap
/// to call either way.
///
/// A refusal is the codec refusing a frame of the shape every real frame
/// will have, so it is an error here, heard before anything is joined —
/// [`PreparedCodedReceiver`](crate::coded_session::PreparedCodedReceiver)'s
/// whole purpose.
pub(crate) fn warm_up(
    decoder: &mut Decoder,
    stage: &mut PlanarStage,
    output: &Output,
    config: &CodedReceiverConfig,
) -> Result<Duration, CodecError> {
    let began = Instant::now();
    let (width, height, depth) = (config.width, config.height, config.frame_depth());
    match output {
        Output::Packed { .. } => {
            let mut view = stage.write_view();
            decoder.finish(&mut CodecFrameMut {
                width,
                height,
                chroma: config.frame_chroma(),
                depth,
                storage: view.storage(),
            })?;
        }
        Output::Gpu { pool, .. } => {
            // Held all at once, so each `acquire` is a different frame.
            let mut frames: Vec<_> = std::iter::from_fn(|| pool.acquire()).collect();
            for planes in &mut frames {
                let mut view = planes.stage_mut().write_view();
                decoder.finish(&mut CodecFrameMut {
                    width,
                    height,
                    chroma: config.chroma,
                    depth,
                    storage: view.storage(),
                })?;
            }
        }
    }
    Ok(began.elapsed())
}

/// The decode thread's Mach reservation on macOS (LX-15), as `(period,
/// computation)` in nanoseconds: the stream's frame period, and the
/// measured CPU time a decode takes for this many pixels down this path,
/// with headroom. Linux ignores both and uses `SCHED_FIFO` 22.
///
/// # Measured, not guessed — and CPU time, not wall clock (MV-26)
///
/// A reservation's `computation` is CPU time the thread needs each period.
/// LX-15 sized it from wall-clock decode time, and a GPU decode spends
/// most of that blocked on the GPU: on lab-brat (M1), a 4-tile 4K60
/// PyroWave wall's decode thread measured **6.76 ms a frame by the clock
/// and 0.19 ms of CPU**, and `probe live` on the same stream 0.90 ms of
/// CPU. The old figure claimed 8.3 ms of every 16.7 — half a core per
/// tile, two cores for a 4-tile wall — for a thread using 1–5 % of one.
///
/// | Path | 2160p | Where |
/// |---|---|---|
/// | GPU frames (IOSurface), CPU time | 0.19–0.90 ms | MV-26, lab-brat |
/// | host planes + pack (M1), wall clock | 11.9 ms at 1080p | LX-09 |
///
/// So 110 µs of CPU per megapixel into GPU frames (the higher of the two,
/// rounded up). The host-plane path has not been measured as CPU time; it
/// keeps LX-09's wall-clock figure, and since its unpack and pack run on
/// the CPU it is the nearer of the two to being right.
///
/// # The guards
///
/// [`HEADROOM_NUMER`]/[`HEADROOM_DENOM`] over the measured mean, as the
/// receive thread's (`lunalux-net`'s `receive_computation_ns`). Clamped to
/// the kernel's 50 µs floor and to half the period (and the kernel's 50 ms
/// ceiling): `constraint` is twice `computation` (ADR 0009) and must fit a
/// period, and a decoder that needs more than half its period is the
/// bottleneck, which a larger claim does not rescue.
pub(crate) fn decode_reservation(config: &CodedReceiverConfig, gpu: bool) -> (u64, u64) {
    /// Into GPU frames, CPU time: 0.90 ms / 8.29 Mpx (MV-26, lab-brat).
    const GPU_NS_PER_MPIXEL: u64 = 110_000;
    /// Into host planes, then packed: 11.9 ms / 2.07 Mpx on the M1 (LX-09).
    const PACKED_NS_PER_MPIXEL: u64 = 5_740_000;
    const HEADROOM_NUMER: u64 = 3;
    const HEADROOM_DENOM: u64 = 2;
    const KERNEL_MIN_NS: u64 = 50_000;
    const KERNEL_MAX_NS: u64 = 50_000_000;

    let rate = config.frame_rate;
    let period = (1_000_000_000u128 * rate.den.max(1) as u128 / rate.num.max(1) as u128) as u64;
    let per_mpixel = if gpu {
        GPU_NS_PER_MPIXEL
    } else {
        PACKED_NS_PER_MPIXEL
    };
    let pixels = config.width as u64 * config.height as u64;
    let measured = pixels * per_mpixel / 1_000_000;
    let with_headroom = measured * HEADROOM_NUMER / HEADROOM_DENOM;
    let ceiling = (period / 2).clamp(KERNEL_MIN_NS, KERNEL_MAX_NS);
    (period, with_headroom.clamp(KERNEL_MIN_NS, ceiling))
}

/// The decode thread body: decode every frame handed over, in order, until
/// the session thread has stopped and nothing is left waiting. The frame in
/// flight at teardown is among them, so it is still delivered flagged.
///
/// **Hands the decoder back rather than destroying it** (MV-26). Destroying
/// a GPU decoder takes the process's GPU lock and stalls every other
/// decoder still working (LX-15). Whoever joins this thread decides when
/// the decoder goes: at once for one session stopping on its own, and only
/// after every session has finished decoding when a whole engine shuts
/// down.
///
/// **Only the decoder.** Everything else goes as the thread ends, as it
/// always did — above all the frame senders, so a consumer sees its queue
/// disconnect the moment the session has ended, not when someone gets
/// round to joining it. Kept, they held every ended session's queue open
/// until its engine shut down.
pub(crate) fn run(mut decode: Decode, queue: DecodeQueue) -> Decoder {
    while let Some(frame) = queue.take() {
        if let Some(facts) = frame.facts {
            decode
                .stats
                .decode_waited(frame.closed_at.elapsed().as_nanos() as u64);
            decode.decode(&frame, facts);
        }
        queue.give_back(frame);
    }
    let Decode { decoder, .. } = decode;
    decoder
}

impl Decode {
    /// One frame: a buffer first, then the units, then the picture.
    ///
    /// The buffer is taken *before* the decoder hears of the frame, so a
    /// frame with nowhere to go is dropped without the decoder ever
    /// starting it — there is no half-fed decoder frame to throw away.
    fn decode(&mut self, frame: &CodedFrame, facts: FrameFacts) {
        match &self.output {
            Output::Packed { pool, .. } => {
                let Some(mut buf) = pool.acquire() else {
                    // Every frame buffer is still held by the consumer or
                    // the queue. Honest failure: count it, keep going.
                    self.stats.frame_dropped_no_buffer();
                    return;
                };
                let accepted = self.feed(frame);
                if !self.decode_into(&mut buf) {
                    self.stats.frame_dropped_decode();
                    return;
                }
                let frame = VideoFrame {
                    format: self.config.format,
                    width: self.config.width,
                    height: self.config.height,
                    data: buf,
                    rtp_time: facts.rtp_time,
                    arrival: facts.arrival,
                    integrity: self.integrity(facts, accepted),
                    index: facts.index,
                };
                let Output::Packed { tx, .. } = &self.output else {
                    unreachable!("matched above");
                };
                self.note_received(facts.arrival);
                let delivery = tx.send(frame);
                self.count_delivery(delivery);
            }
            Output::Gpu { pool, .. } => {
                // Every GPU frame is held by the queue or by a display still
                // reading one. Counted exactly as the packed path counts it.
                let Some(planes) = pool.acquire() else {
                    self.stats.frame_dropped_no_buffer();
                    return;
                };
                let accepted = self.feed(frame);
                self.finish_gpu_frame(planes, facts, accepted);
            }
        }
    }

    /// Hand the frame's units to the decoder; how many it took.
    fn feed(&mut self, frame: &CodedFrame) -> u32 {
        let mut accepted = 0;
        for unit in frame.units() {
            match self.decoder.packet(unit) {
                Ok(()) => {
                    self.stats.unit_decoded();
                    accepted += 1;
                }
                // The decoder refusing a *whole* unit is the codec's doing,
                // not the network's, and is counted apart from `units_lost`.
                Err(_) => self.stats.unit_refused(),
            }
        }
        accepted
    }

    /// `Complete` only if the network delivered it whole *and* the decoder
    /// took something from it — the session's old test, with its second
    /// half answered here, where the decoder is.
    fn integrity(&self, facts: FrameFacts, accepted: u32) -> FrameIntegrity {
        if facts.clean && accepted > 0 {
            return FrameIntegrity::Complete;
        }
        if facts.at_teardown {
            self.stats.frame_damaged_at_teardown();
        } else {
            self.stats.frame_damaged();
        }
        FrameIntegrity::Damaged {
            missing_packets: facts.missing,
        }
    }

    fn count_delivery(&self, delivery: queue::Delivery) {
        match delivery {
            queue::Delivery::Queued => self.stats.frame_delivered(),
            queue::Delivery::EvictedOldest => {
                self.stats.frame_delivered();
                self.stats.frame_dropped_consumer();
            }
            queue::Delivery::NoConsumer => self.stats.frame_dropped_consumer(),
        }
    }

    /// The GPU consumer's half (LX-09): decode straight into GPU-resident
    /// planes in the codec's own chroma, and hand them over. No pack, and
    /// nothing comes back through host memory — `pack` is never recorded on
    /// this path, so its mean reads zero because it *is* zero.
    fn finish_gpu_frame(
        &mut self,
        mut planes: crate::planar_frame::PlanarFrame,
        facts: FrameFacts,
        accepted: u32,
    ) {
        let (width, height, chroma, depth) = (
            self.config.width,
            self.config.height,
            self.config.chroma,
            self.config.frame_depth(),
        );
        let began = Instant::now();
        let decoded = {
            let mut view = planes.stage_mut().write_view();
            let mut out = CodecFrameMut {
                width,
                height,
                chroma,
                depth,
                storage: view.storage(),
            };
            self.decoder.finish(&mut out).is_ok()
        };
        self.stats.decoded(began.elapsed().as_nanos() as u64);
        if !decoded {
            self.stats.frame_dropped_decode();
            return;
        }
        let frame = GpuVideoFrame {
            planes,
            format: self.config.format,
            width,
            height,
            rtp_time: facts.rtp_time,
            arrival: facts.arrival,
            integrity: self.integrity(facts, accepted),
            index: facts.index,
        };
        let Output::Gpu { tx, .. } = &self.output else {
            return;
        };
        self.note_received(facts.arrival);
        let delivery = tx.send(frame);
        self.count_delivery(delivery);
    }

    /// First packet → handed over, taken just before the hand-over as the
    /// -20 path takes it (after that the frame is the consumer's). TOOL-08.
    fn note_received(&self, arrival: MediaTime) {
        let now = self.timebase.now();
        self.stats
            .received(now.0.saturating_sub(arrival.0).max(0) as u64);
    }

    /// Ask the decoder for the frame, then hand back -20 wire bytes.
    ///
    /// **Ruling 8 in the receive direction.** The decoder fills the planar
    /// stage — pgroups never cross the codec boundary in either direction
    /// — and this session packs those samples into `buf`, because
    /// everything downstream of it speaks the engine's wire format. The
    /// session is that edge, and converting here rather than pushing
    /// planar frames outward keeps `VideoFrame` meaning exactly what it
    /// means on the -20 path.
    fn decode_into(&mut self, buf: &mut FrameBuf) -> bool {
        // The frame's own structure, not the decoder's configuration
        // (ruling 1). Still 4:2:2 — ruling 8 changed the layout the codec
        // sees, not the chroma.
        let (width, height, chroma, depth) = (
            self.config.width,
            self.config.height,
            self.config.frame_chroma(),
            self.config.frame_depth(),
        );

        let began = Instant::now();
        let decoded = {
            let Self { decoder, stage, .. } = self;
            let mut view = stage.write_view();
            let mut out = CodecFrameMut {
                width,
                height,
                chroma,
                depth,
                storage: view.storage(),
            };
            decoder.finish(&mut out).is_ok()
        };
        self.stats.decoded(began.elapsed().as_nanos() as u64);
        if !decoded {
            return false;
        }

        // The mirror of the sender's unpack, timed on its own for the same
        // reason: it is the engine's pixel format being paid for, not the
        // codec's work, and it is what disappears for a consumer that can
        // take planar frames.
        let began_pack = Instant::now();
        let packed = self.stage.pack_into(&mut buf[..]);
        self.stats.packed(began_pack.elapsed().as_nanos() as u64);
        packed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(index: u64) -> FrameFacts {
        FrameFacts {
            rtp_time: index as u32,
            arrival: MediaTime(0),
            index,
            clean: true,
            missing: 0,
            at_teardown: false,
        }
    }

    /// A PyroWave description at `width`×`height` and `rate` frames a
    /// second.
    fn pyrowave(width: u32, height: u32, rate: u32) -> CodedReceiverConfig {
        let sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=t\r\nt=0 0\r\n\
             m=video 5004 RTP/AVP 97\r\nc=IN IP4 239.10.10.7/255\r\n\
             a=rtpmap:97 pyrowave/90000\r\n\
             a=fmtp:97 sampling=YCbCr-4:2:2; depth=10; width={width}; height={height}; \
             exactframerate={rate}\r\n"
        );
        let parsed = lunalux_sdp::parse(&sdp).expect("the description parses");
        CodedReceiverConfig::from_stream_description(&parsed.description).expect("receivable")
    }

    /// The macOS declaration at the sizes it was measured at (LX-15,
    /// MV-26). Pinned so a retune has to change the numbers here and say
    /// why.
    #[test]
    fn the_decode_reservation_is_the_measured_time_with_headroom() {
        // 1080p60 into GPU frames: 2.07 Mpx x 110 µs of CPU, x1.5.
        assert_eq!(
            decode_reservation(&pyrowave(1920, 1080, 60), true),
            (16_666_666, 342_144)
        );
        // 4K60 into GPU frames: 8.29 Mpx x 110 µs = 0.91 ms, x1.5 = 1.37
        // ms — where LX-15's wall-clock figure claimed half the period.
        assert_eq!(
            decode_reservation(&pyrowave(3840, 2160, 60), true),
            (16_666_666, 1_368_576)
        );
        // 1080p60 through host planes and the pack: past half the period.
        assert_eq!(
            decode_reservation(&pyrowave(1920, 1080, 60), false).1,
            8_333_333
        );
        // A tiny frame still asks for the kernel's floor, never less.
        assert_eq!(decode_reservation(&pyrowave(64, 32, 60), true).1, 50_000);
        // A slow stream's ceiling is the kernel's 50 ms, not half of 1 s.
        assert_eq!(
            decode_reservation(&pyrowave(3840, 2160, 1), false).1,
            50_000_000
        );
    }

    #[test]
    fn units_come_back_whole_and_in_order() {
        let mut frame = CodedFrame::new();
        frame.push_unit(b"abc");
        frame.push_unit(b"");
        frame.push_unit(b"de");
        let units: Vec<&[u8]> = frame.units().collect();
        assert_eq!(units, [&b"abc"[..], &b""[..], &b"de"[..]]);
        frame.clear();
        assert_eq!(frame.units().count(), 0);
    }

    /// The whole point: the session thread never waits for the decoder, and
    /// a decoder that has not come back for its frames costs the oldest
    /// waiting ones — never the newest, and never a packet.
    #[test]
    fn a_full_handoff_drops_the_oldest_waiting_frame() {
        let (mut feed, queue) = handoff(2);
        for index in 0..5 {
            feed.filling().push_unit(&[index as u8]);
            let dropped = feed.submit(facts(index));
            assert_eq!(dropped, index >= 2, "frame {index}");
        }
        drop(feed);
        let left: Vec<u64> = std::iter::from_fn(|| queue.take())
            .map(|frame| {
                assert_eq!(frame.units().count(), 1);
                frame.facts.unwrap().index
            })
            .collect();
        assert_eq!(left, [3, 4]);
    }

    /// Buffers go round; nothing is created after the first `depth + 2`,
    /// however frames are dropped or decoded.
    #[test]
    fn buffers_are_recycled_not_made() {
        let (mut feed, queue) = handoff(1);
        let mut decoded = 0;
        for index in 0..100u64 {
            feed.filling().push_unit(&[0; 64]);
            feed.submit(facts(index));
            if index % 3 == 0 {
                let frame = queue.take().expect("a frame is waiting");
                decoded += 1;
                queue.give_back(frame);
            }
            let state = queue.shared.lock();
            // filling (1) + waiting + free = depth + 2 when nothing is held.
            assert_eq!(1 + state.waiting.len() + state.free.len(), 3);
        }
        assert!(decoded > 0);
    }

    /// A decode thread waiting on an empty hand-off wakes when the session
    /// ends, having decoded everything that was handed over.
    #[test]
    fn the_decode_side_ends_after_the_last_frame() {
        let (mut feed, queue) = handoff(3);
        let taker = std::thread::spawn(move || std::iter::from_fn(|| queue.take()).count());
        feed.submit(facts(0));
        feed.submit(facts(1));
        drop(feed);
        assert_eq!(taker.join().unwrap(), 2);
    }
}
