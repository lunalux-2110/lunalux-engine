//! The same proof as `no_alloc_steady_state.rs`, for the *audio* session
//! path: parse, sequence accounting, the pooled packet buffer, and delivery.
//!
//! # Why this is a second binary rather than a second test
//!
//! `#[global_allocator]` is process-wide and so is the counter behind it,
//! and `cargo test` runs a binary's tests on parallel threads. Two
//! measuring tests in one binary therefore count each other's *setup* —
//! reading a multi-megabyte pcap fixture, allocating a pool — inside their
//! own measured windows, which is how a clean path comes out at "one
//! allocation per packet" for reasons that have nothing to do with it.
//! (`cargo-nextest`, which `scripts/test-gate.sh` uses, gives each test its
//! own process and would hide this; plain `cargo test` would not. A proof
//! that depends on which runner you used is not a proof.) So: one measuring
//! test per binary, and the video path keeps the original.
//!
//! # The method
//!
//! Same as the video harness. An allocator that counts every allocation the
//! whole process makes, the session thread included, since it has no
//! allocator of its own. Everything deliberate — the packets, their pool,
//! the engine, the session thread — happens before the counter is read; a
//! warm-up lets every lazy initialisation happen; twenty thousand real
//! packets are then pushed through a real session, and the counter is read
//! again. The delta must be zero.
//!
//! Audio is a *harder* case than video for this rule, which is why it is
//! worth its own binary. A video session takes a frame buffer from the pool
//! and hands it to the consumer sixty times a second; an audio session does
//! the same thing a thousand times a second, and the delivery queue's mutex
//! is taken every one of those times. If anything on that path allocated,
//! it would allocate at a thousand times a second per stream.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{BufferPool, FlowId, RxPacket, RxStatsSnapshot};
use lunalux_stream::{AudioReceiver, AudioReceiverConfig, Engine, PacketSource};
use lunalux_timebase::{MediaTime, MockTimeBase, TimeBase};
use st2110_core::audio::{self, AudioFormat};
use st2110_core::rtp;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

struct CountingAllocator;

// SAFETY: every method forwards to the system allocator with the same
// arguments and returns its result unchanged; the only addition is a relaxed
// counter bump, which allocates nothing itself.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The description the replayed flow answers to — the one
/// `lunalux-pattern tone` generates, minus the addressing.
const SDP: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=tone\r\nt=0 0\r\n\
m=audio 5006 RTP/AVP 97\r\nc=IN IP4 127.0.0.1\r\n\
a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n";

/// Packets to replay: twenty seconds of 1 ms audio, so anything allocating
/// per packet shows up as tens of thousands rather than a handful that
/// could be argued about.
const PACKETS: usize = 20_000;

/// Packets consumed before the counter is read, so every lazy
/// initialisation on both threads has already happened.
const WARMUP: usize = 200;

/// Sample frames in a 1 ms packet at 48 kHz.
const FRAMES: u32 = 48;

/// The delivery queue's depth below — and how many packets the replay may
/// run ahead of this test's consumer (see [`Replay`]).
const QUEUED_PACKETS: usize = 8;

/// Packets this test's consumer has taken, shared with [`Replay`].
static TAKEN: AtomicU64 = AtomicU64::new(0);

/// A 2110-30 flow, built before the measured window and replayed through a
/// real audio session.
///
/// Everything it hands over was allocated up front: the datagrams, their
/// pool buffers, and the queue it pops them from. Which is the point — a
/// source that allocated per packet would be measuring itself.
///
/// And it hands them over no faster than this test takes them back out:
/// never more than [`QUEUED_PACKETS`] ahead of the consumer (TEST-05).
/// Unpaced, the session ran all twenty thousand through while a loaded
/// machine had the consumer descheduled, the eight-deep newest-wins queue
/// evicted all but the last few, and the warm-up waited for two hundred
/// packets that no longer existed until the 60-second deadline — a stack
/// sample of that run showed the session thread already gone and the
/// consumer spinning in the warm-up. A live flow is one packet a
/// millisecond; this replay now cannot outrun its consumer either. Every
/// packet still crosses the real session, and the same sixteen buffers are
/// recycled throughout. Allocation-free: one atomic load per packet.
struct Replay {
    packets: VecDeque<RxPacket>,
    handed: u64,
}

impl PacketSource for Replay {
    fn try_recv(&mut self) -> Option<RxPacket> {
        if self.handed >= TAKEN.load(Ordering::Acquire) + QUEUED_PACKETS as u64 {
            return None;
        }
        let packet = self.packets.pop_front()?;
        self.handed += 1;
        Some(packet)
    }
    fn is_running(&self) -> bool {
        !self.packets.is_empty()
    }
    fn stats_snapshot(&self) -> RxStatsSnapshot {
        RxStatsSnapshot::default()
    }
    fn queued(&self) -> usize {
        self.packets.len()
    }
}

#[test]
fn steady_state_audio_delivery_allocates_nothing() {
    // Every allocation this test makes on purpose happens in this block,
    // before the measured window.
    let format = AudioFormat::l24_48k_stereo();
    let config = {
        let parsed = lunalux_sdp::parse(SDP).expect("the description parses");
        AudioReceiverConfig::from_stream_description(&parsed.description)
            .expect("and is receivable")
            // Deliberately tight: sixteen buffers and an eight-packet
            // queue, so buffers are recycled continuously rather than
            // there being one spare per packet in the replay.
            .with_audio_buffers(16, QUEUED_PACKETS)
    };

    let samples = vec![1234i32; FRAMES as usize * format.channels as usize];
    let mut payload = vec![0u8; format.payload_bytes(FRAMES)];
    audio::pack(&format, &samples, &mut payload).expect("in range");

    let pool = BufferPool::new(PACKETS, 512).expect("one buffer per replayed packet");
    let mut packets = VecDeque::with_capacity(PACKETS);
    for i in 0..PACKETS {
        let header = rtp::RtpHeader {
            marker: false,
            payload_type: 97,
            sequence_number: i as u16,
            timestamp: (i as u32).wrapping_mul(FRAMES),
            ssrc: 0x5EED,
            csrc: [0; rtp::MAX_CSRC],
            csrc_count: 0,
            extension: None,
            padding_len: None,
        };
        let mut data = pool.acquire().expect("one buffer per packet");
        let len = rtp::build_into(data.fill_mut(), &header, None, &payload).expect("builds");
        data.set_len(len);
        packets.push_back(RxPacket {
            data,
            rx_time: MediaTime(i as i64 * 1_000_000),
            flow: FlowId(0),
        });
    }

    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);
    let receiver = engine
        .add_audio_receiver_with_source(config, Replay { packets, handed: 0 }, FlowId(0))
        .expect("session starts");

    let mut warmed = 0usize;
    while warmed < WARMUP {
        if take(&receiver) {
            warmed += 1;
        }
    }

    let before = ALLOCATIONS.load(Ordering::Relaxed);
    while receiver.audio().is_connected() || receiver.audio().queued() > 0 {
        take(&receiver);
    }
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;

    // Read the counters only after the session thread is joined, so the
    // numbers are final — and only after the measurement, since formatting
    // them allocates.
    let stats = engine
        .stop_audio_session(receiver.id())
        .expect("the session was running");
    assert_eq!(
        stats.packets_delivered, PACKETS as u64,
        "the measured run was not the clean path we think it was: {stats:#?}"
    );
    assert_eq!(stats.packets_lost_net(), 0, "{stats:#?}");
    assert_eq!(stats.payload_errors, 0, "{stats:#?}");
    assert_eq!(stats.packets_dropped_no_buffer, 0, "{stats:#?}");
    assert_eq!(
        allocations,
        0,
        "{allocations} heap allocations while delivering {} audio packets — something on the \
         audio session path is allocating per packet",
        PACKETS - WARMUP
    );
}

/// Take one packet if there is one, and drop it (recycling its buffer).
/// Allocation-free: spins rather than sleeping so the whole loop stays
/// inside the steady state being measured.
fn take(receiver: &AudioReceiver) -> bool {
    if receiver.audio().try_recv().is_some() {
        TAKEN.fetch_add(1, Ordering::Release);
        return true;
    }
    assert!(
        Instant::now() < deadline(),
        "the session stopped delivering audio"
    );
    std::hint::spin_loop();
    false
}

/// A generous ceiling on how long the replay may take, computed once.
fn deadline() -> Instant {
    use std::sync::OnceLock;
    static DEADLINE: OnceLock<Instant> = OnceLock::new();
    *DEADLINE.get_or_init(|| Instant::now() + Duration::from_secs(60))
}
