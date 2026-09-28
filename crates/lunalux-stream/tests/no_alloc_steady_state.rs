//! Proof, not assertion, for the hot-path rule "no per-packet heap
//! allocation in steady state" (conventions.md) — extended from the RX path
//! (`lunalux-net/tests/no_alloc_steady_state.rs`) to cover the *session*
//! path: parse, reassembly, pixel placement, frame pooling and delivery.
//!
//! Same method as the net-crate harness, for the same reason: a global
//! allocator that counts every allocation the whole process makes, the session
//! thread included, since it has no allocator of its own. A warm-up lets every
//! lazy initialisation happen, the counter is read, tens of thousands of real
//! packets from the oracle capture are pushed through a real session, and the
//! counter is read again. The delta must be zero.
//!
//! It lives in its own test binary because `#[global_allocator]` is
//! process-wide; the other tests should not pay for the counting.

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{RxPacket, RxStatsSnapshot};
use lunalux_stream::{Engine, PacketSource, ReceiverConfig};
use lunalux_timebase::{MockTimeBase, TimeBase};
use support::{Capture, ReplaySource};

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

const PCAP: &str = "bmd_1080p60_colorbars.pcap";
const SDP: &str = "bmd_1080p60_colorbars.sdp";
const GROUP: Ipv4Addr = Ipv4Addr::new(239, 10, 10, 1);
const PORT: u16 = 5004;
const PACKETS_PER_FRAME: u64 = 4320;
/// The frame queue's depth below — and how many frames the replay may run
/// ahead of this test's consumer (see [`Lockstep`]).
const QUEUED_FRAMES: usize = 2;

/// Frames this test's consumer has taken, shared with [`Lockstep`].
static TAKEN: AtomicU64 = AtomicU64::new(0);

/// The replay, handed to the session no faster than this test takes frames
/// back out: never more than [`QUEUED_FRAMES`] frames ahead of the consumer.
///
/// TEST-05. The bare replay is unpaced — thousands of packets as fast as
/// the session thread can take them — so on a loaded machine a consumer
/// descheduled for a few milliseconds came back to a queue that had already
/// evicted a frame (`frames_dropped_consumer: 1`), and the run failed its
/// "clean path" precondition for a reason that had nothing to do with
/// allocation. A live flow cannot outrun its consumer by a whole queue in a
/// few milliseconds; this makes the replay behave the same way. Every
/// packet still goes through the real session, and buffers are still
/// recycled on every frame. Allocation-free: one atomic load per packet.
struct Lockstep(ReplaySource, u64);

impl PacketSource for Lockstep {
    fn try_recv(&mut self) -> Option<RxPacket> {
        let allowed = (TAKEN.load(Ordering::Acquire) + QUEUED_FRAMES as u64) * PACKETS_PER_FRAME;
        if self.1 >= allowed {
            return None;
        }
        let packet = self.0.try_recv()?;
        self.1 += 1;
        Some(packet)
    }
    fn is_running(&self) -> bool {
        self.0.is_running()
    }
    fn stats_snapshot(&self) -> RxStatsSnapshot {
        self.0.stats_snapshot()
    }
}

#[test]
fn steady_state_frame_assembly_allocates_nothing() {
    // Every allocation this test makes on purpose happens here, before the
    // measured window: reading the capture, building the session, spawning its
    // thread.
    let Some(pcap) = support::read_fixture(PCAP) else {
        return;
    };
    let Some(sdp) = support::read_fixture(SDP) else {
        return;
    };
    let capture = Capture::read(&pcap, GROUP, PORT);
    let packets = capture.len() as u64;
    let payloads = Arc::new(capture.payloads);

    let parsed = lunalux_sdp::parse(&String::from_utf8(sdp).expect("SDP is text"))
        .expect("fixture SDP parses");
    let config = ReceiverConfig::from_stream_description(&parsed.description)
        .expect("fixture SDP is receivable")
        // Deliberately tight: three frame buffers and a two-frame queue, so
        // buffers are recycled continuously rather than there being one spare
        // per frame in the capture.
        .with_frame_buffers(3, QUEUED_FRAMES);

    let clock = Arc::new(MockTimeBase::new());
    let mut engine = Engine::new(Arc::clone(&clock) as Arc<dyn TimeBase>);
    let receiver = engine
        .add_receiver_with_source(
            config,
            Lockstep(
                ReplaySource::new(
                    payloads,
                    clock,
                    Duration::from_nanos(3_858),
                    lunalux_net::FlowId(0),
                ),
                0,
            ),
            lunalux_net::FlowId(0),
        )
        .expect("session starts");

    // Warm-up: the first two frames pay for anything the session thread
    // initialises lazily, and for this thread's first pass through the queue.
    let mut frames = 0usize;
    while frames < 2 {
        if take_frame(&receiver) {
            frames += 1;
        }
    }

    let before = ALLOCATIONS.load(Ordering::Relaxed);
    while receiver.frames().is_connected() || receiver.frames().queued() > 0 {
        if take_frame(&receiver) {
            frames += 1;
        }
    }
    let allocations = ALLOCATIONS.load(Ordering::Relaxed) - before;

    // Read the counters only after the session thread is joined, so the
    // numbers are final — and only after the measurement, since formatting
    // them allocates.
    let stats = engine.shutdown();
    let stats = stats.first().expect("one session").1;
    assert_eq!(
        stats.packets_placed, packets,
        "the measured run was not the clean path we think it was: {stats:#?}"
    );
    assert_eq!(stats.frames_completed, packets / PACKETS_PER_FRAME);
    assert_eq!(stats.frames_dropped(), 0, "{stats:#?}");
    assert_eq!(frames, (packets / PACKETS_PER_FRAME) as usize);
    assert_eq!(
        allocations,
        0,
        "{allocations} heap allocations while assembling {} packets into frames — \
         something on the session path is allocating per packet",
        packets - 2 * PACKETS_PER_FRAME
    );
}

/// Take one frame if there is one, and drop it (recycling its buffer).
/// Allocation-free: spins rather than sleeping so the whole loop stays inside
/// the steady state being measured.
fn take_frame(receiver: &lunalux_stream::Receiver) -> bool {
    if receiver.frames().try_recv().is_some() {
        TAKEN.fetch_add(1, Ordering::Release);
        return true;
    }
    assert!(
        Instant::now() < deadline(),
        "the session stopped delivering frames"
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
