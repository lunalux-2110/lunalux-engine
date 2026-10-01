//! MV-05's acceptance: **a compressed tile is a tile.**
//!
//! MV-02 made compressed walls a thing people will want and left a
//! compressed session on a socket of its own; MV-03 therefore had to refuse
//! one from a live wall by name, because a patch is a *join* and there was
//! nothing to join a coded flow onto. This file is the claim that both of
//! those are closed:
//!
//! - a mixed wall — raw tiles and a compressed tile side by side — runs on
//!   **one** RX thread and one tap, with every tile naming a flow of it;
//! - patching the compressed tile disturbs no raw neighbour;
//! - patching a raw tile disturbs no compressed neighbour;
//! - patching one compressed tile disturbs no *other* compressed tile;
//! - ten alternating patches leak neither a session nor a slot;
//! - one source on two tiles — or all four of a 2×2 — delivers to every
//!   one of them, raw or compressed, at startup or patched in, and taking
//!   one tile off it leaves the others alone (MV-28).
//!
//! **The method is MV-03's, deliberately unchanged**: identity first
//! (`Arc::ptr_eq` on the tiles that were not named, before any counter is
//! read, because counter equality across a restart would pass for the wrong
//! reason), then the neighbours' damage, loss and drop counters across the
//! patch window. What is new here is only what the tiles are — and, since
//! TEST-06, what "drop" means: see [`Undisturbed`].
//!
//! # What generates the compressed stream
//!
//! A real ST 2110-22 sender in this process, through the **null codec
//! loaded from a real dylib** — the same plugin, the same registry and the
//! same `dlopen` a PyroWave stream would take, so nothing about the
//! receive path is mocked to make this pass. Each compressed source binds
//! nothing itself: it sends to a free loopback port, and the wall's tile is
//! what binds it. While a compressed tile is *unpatched* its sender's
//! datagrams are refused by the kernel and counted as send errors, which is
//! the honest shape of "nobody is watching this stream" and is why the
//! alternating-patch arm can turn one off and on again ten times.

mod support;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lunalux_codec_host::{Chroma, CodecPlugin, CodecRegistry, Depth};
use lunalux_ports::free_port;
use lunalux_sdp::model::Rational;
use lunalux_stream::{CodedSenderConfig, Delivery, Engine};
use lunalux_timebase::{SystemTimeBase, TimeBase};
use lunalux_view::source::{self, RunningSource, RunningSources, SdpInput, SourceSpec};
use lunalux_view::synthetic::{self, SyntheticSender};
use st2110_core::format::{Colorimetry, VideoFormat};

/// Small and slow, for MV-03's reason: this measures whether a patch
/// disturbs a neighbour, and 1080p60 on loopback measures what loopback can
/// carry. The compressed tile is the same size as the raw ones so that no
/// arm here is really a geometry comparison.
const WIDTH: u32 = 320;
const HEIGHT: u32 = 64;
const FPS: u32 = 30;

// ---------------------------------------------------------------------
// The tiles
// ---------------------------------------------------------------------

/// A raw synthetic tile this file can tell apart from the others.
///
/// Distinct geometry per tile on purpose (MV-03): with identical specs a
/// patch cannot distinguish one running session from another, so a test
/// built on them could only say that *some* session survived.
fn raw(tag: u32) -> SourceSpec {
    SourceSpec::Synthetic {
        width: WIDTH,
        height: HEIGHT + tag * 2,
        fps: FPS,
        drift_ppm: 0.0,
    }
}

/// A compressed ST 2110-22 sender on loopback, and the tile spec that
/// receives it.
///
/// The engine is held rather than the sender handle: the producer thread
/// owns the handle (it is what submits frames), and shutting the engine
/// down is what stops both.
struct CodedSource {
    engine: Engine,
    stop: Arc<AtomicBool>,
    producer: Option<JoinHandle<()>>,
    spec: SourceSpec,
}

impl CodedSource {
    /// Start one, aimed at a free loopback port nothing has bound.
    fn start(codec_dir: &Path, plugin: &CodecPlugin, name: &str) -> Self {
        Self::start_sized(codec_dir, plugin, name, false)
    }

    /// Start one sending ADR 0035's large packets, whose file declares
    /// `MAXUDP=8020` (TR-10).
    fn start_large(codec_dir: &Path, plugin: &CodecPlugin, name: &str) -> Self {
        Self::start_sized(codec_dir, plugin, name, true)
    }

    fn start_sized(codec_dir: &Path, plugin: &CodecPlugin, name: &str, large: bool) -> Self {
        let port = free_port();
        let mut config = CodedSenderConfig::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            // The null codec's media subtype. What goes in the SDP's
            // `a=rtpmap`, and therefore what the wall's tile resolves a
            // decoder by.
            "lunalux-null",
            VideoFormat::ycbcr422_10(Colorimetry::Bt709),
            WIDTH,
            HEIGHT,
            Rational::new(FPS, 1),
        )
        .expect("a compressed sender configuration");
        config.name = name.to_string();
        // ADR 0026 decision 4: 4:4:4, never 4:2:0.
        config.chroma = Chroma::Yuv444;
        config.depth = Depth::Ten;
        // 1200, so the null codec's units span more than one datagram —
        // C-01's oversized-block case, in an acceptance run rather than
        // only in a unit test.
        config.payload_budget = 1200;
        config.packet_buffer_bytes = 1500;
        if large {
            config = config.with_scaled_payload_budget(lunalux_stream::LARGE_PACKET_PAYLOAD_BUDGET);
        }

        let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
        let mut engine = Engine::new(timebase);
        let sender = engine
            .add_coded_sender(config, plugin)
            .expect("a compressed sender starts");
        // Captured before the handle is moved onto the producer thread: the
        // SDP is what the tile is configured from, so a mistake in what the
        // sender says about itself is a mistake in what the wall receives.
        let sdp = sender.sdp();

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let producer = thread::Builder::new()
            .name(format!("mv05-coded-producer-{port}"))
            .spawn(move || {
                let mut number = 0u64;
                while !thread_stop.load(Ordering::Acquire) {
                    let Some(mut buf) = sender.acquire() else {
                        thread::sleep(Duration::from_micros(200));
                        continue;
                    };
                    // Self-describing, so a frame that arrives is provably
                    // this sender's rather than a stale pool buffer.
                    buf.fill((number % 251) as u8 + 1);
                    if sender.queued() >= 2 {
                        thread::sleep(Duration::from_micros(200));
                        continue;
                    }
                    match sender.submit(buf) {
                        Delivery::Queued | Delivery::EvictedOldest => number += 1,
                        Delivery::NoConsumer => break,
                    }
                }
            })
            .expect("the producer thread starts");

        let spec = SourceSpec::Live {
            sdp: Some(SdpInput {
                what: format!("the compressed sender on port {port}"),
                text: sdp,
                name: None,
            }),
            addr: None,
            port: None,
            width: None,
            height: None,
            payload_type: None,
            iface: None,
            codec_dir: Some(codec_dir.to_path_buf()),
        };
        Self {
            engine,
            stop,
            producer: Some(producer),
            spec,
        }
    }

    /// The tile spec that receives this sender.
    fn spec(&self) -> SourceSpec {
        self.spec.clone()
    }

    /// The same tile, naming the interface it arrives on (RX-01).
    ///
    /// A wall that opens a flow-less tap opens it on one *named*
    /// interface, and a flow joining a BPF-backed thread is placed by
    /// matching that name — so a tile that says `InterfaceSelector::
    /// Default` cannot be placed on a tap, and would be refused by name.
    /// Naming it is what a real patched tile does: the multiviewer builds
    /// every spec with the wall's own `--iface`. Saying it here is what
    /// makes these tests mean the same thing on a host that can open a
    /// tap and one that cannot.
    fn spec_on(&self, iface: &str) -> SourceSpec {
        match self.spec.clone() {
            SourceSpec::Live { sdp, codec_dir, .. } => SourceSpec::Live {
                sdp,
                addr: None,
                port: None,
                width: None,
                height: None,
                payload_type: None,
                iface: Some(iface.to_string()),
                codec_dir,
            },
            other => other,
        }
    }
}

impl Drop for CodedSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(producer) = self.producer.take() {
            let _ = producer.join();
        }
        self.engine.shutdown();
    }
}

/// The staged codec directory and the plugin out of it, in the shape a real
/// one arrives: a dylib in a directory, loaded through `CodecRegistry`.
fn codecs() -> (support::CodecDir, CodecPlugin) {
    let staged = support::CodecDir::with_null("null");
    let registry = CodecRegistry::load_dir(staged.path()).expect("the staged directory loads");
    let plugin = registry
        .find_by_id("null")
        .expect("the null codec loads")
        .clone();
    (staged, plugin)
}

// ---------------------------------------------------------------------
// MV-03's measurement, unchanged
// ---------------------------------------------------------------------

/// Everything about one tile that a patch must not move: what happens to
/// its stream between the wire and the frame being handed over.
///
/// **Not `frames_dropped_consumer`** (TEST-06). That counts frames this
/// file's own consumer did not collect in time, and the consumer is the
/// test thread, which is busy inside `patch()` for the whole patch. On
/// the-brain beside two rebuilding worktrees (load 85–110), 8 of 25 runs
/// saw it rise by 1 to 40 frames while damage, loss and no-buffer drops
/// stayed 0 in every one: the harness falling behind, not the tile. The
/// one way a patch *could* make a neighbour drop frames for its consumer
/// is to cut that consumer off, so [`until_collected`] asks every
/// untouched tile's consumer to collect a frame after the patch — with a
/// hang guard's patience, not a rate.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Undisturbed {
    damaged: u64,
    lost: u64,
    dropped_no_buffer: u64,
}

fn undisturbed(stream: &RunningSource) -> Undisturbed {
    let stats = stream.stats();
    Undisturbed {
        damaged: stats.frames_damaged,
        lost: stats.packets_lost,
        dropped_no_buffer: stats.frames_dropped_no_buffer,
    }
}

fn frames(stream: &RunningSource) -> u64 {
    stream.stats().frames_completed
}

/// Drain every stream for a while, so the wall is running rather than
/// merely started, and say how many frames each tile's consumer collected.
/// A consumer that never reads makes the session count evictions.
fn run_for(sources: &RunningSources, how_long: Duration) -> Vec<u64> {
    let mut collected = vec![0u64; sources.streams().len()];
    let until = Instant::now() + how_long;
    while Instant::now() < until {
        for (stream, collected) in sources.streams().iter().zip(&mut collected) {
            while stream.frames().try_recv().is_some() {
                *collected += 1;
            }
            // A compressed tile's frames arrive as GPU planes where the
            // window takes them that way (LX-09, V-06).
            if let Some(frames) = stream.gpu_frames() {
                while frames.try_recv().is_some() {
                    *collected += 1;
                }
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    collected
}

/// Wait until every tile has completed a frame, so nothing is measured
/// before the wall is up. Generous: a debug build decoding on a loaded
/// machine is slow, and a flaky timeout is worse than a slow test.
fn wait_until_running(sources: &RunningSources, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        run_for(sources, Duration::from_millis(50));
        if sources.streams().iter().all(|stream| frames(stream) > 0) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: a tile never delivered a frame, so nothing here measures a patch"
        );
    }
}

/// Drain until each of `tiles` has handed its consumer a frame. As
/// generous as [`wait_until_running`], for the same reason: this asks
/// whether a consumer is still connected, not how fast a loaded machine
/// delivers.
fn until_collected(sources: &RunningSources, tiles: &[usize], what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut collected = vec![0u64; sources.streams().len()];
    loop {
        for (total, got) in collected
            .iter_mut()
            .zip(run_for(sources, Duration::from_millis(50)))
        {
            *total += got;
        }
        if tiles.iter().all(|&tile| collected[tile] > 0) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: a consumer collected nothing in 15 s ({collected:?} by tile)"
        );
    }
}

/// Every tile is on one shared RX thread, named by flow rather than
/// assumed from a count.
fn assert_one_tap(wall: &RunningSources, what: &str) {
    assert_eq!(
        wall.rx_thread_count(),
        1,
        "{what}: {} RX threads, so {} taps — the whole point of a shared tap is that there is \
         one (M4-08 measured a tap per tile at 37.6% loss)",
        wall.rx_thread_count(),
        wall.rx_thread_count()
    );
    let flows: Vec<_> = wall.streams().iter().map(|s| s.flow()).collect();
    assert!(
        flows.iter().all(Option::is_some),
        "{what}: a tile is not on the shared thread at all: {flows:?} — a `None` here is a \
         session that opened its own socket, which for a compressed tile is exactly what MV-05 \
         removed"
    );
    let mut distinct = flows.clone();
    distinct.sort_by_key(|flow| flow.map(|f| f.0));
    distinct.dedup();
    assert_eq!(
        distinct.len(),
        flows.len(),
        "{what}: two tiles claim the same flow of the shared thread: {flows:?}"
    );
}

// ---------------------------------------------------------------------
// The acceptance
// ---------------------------------------------------------------------

#[test]
fn a_mixed_wall_runs_on_one_tap() {
    let (dir, plugin) = codecs();
    let coded = CodedSource::start(dir.path(), &plugin, "mv05-mixed");

    let wall = source::start_growable(&[raw(0), raw(1), coded.spec()], 4, None)
        .expect("a wall of two raw tiles and one compressed tile starts");
    assert_eq!(wall.streams().len(), 3);
    wait_until_running(&wall, "a mixed wall");

    assert_one_tap(&wall, "a mixed wall");
    assert_eq!(
        wall.session_count(),
        3,
        "three tiles, three sessions — two uncompressed and one compressed"
    );
    assert!(
        wall.streams()[2].is_coded(),
        "the third tile's stream is the compressed one"
    );
    assert!(
        wall.streams()[2]
            .coded_stats()
            .is_some_and(|coded| coded.frames_delivered > 0),
        "the compressed tile delivered no decoded frame, so nothing here received -22 at all"
    );

    eprintln!(
        "  mixed wall: {} sessions on {} RX thread(s), flows {:?}; frames {} / {} / {} (the \
         third compressed)",
        wall.session_count(),
        wall.rx_thread_count(),
        wall.streams()
            .iter()
            .map(|s| s.flow().map(|f| f.0))
            .collect::<Vec<_>>(),
        frames(&wall.streams()[0]),
        frames(&wall.streams()[1]),
        frames(&wall.streams()[2]),
    );

    wall.shutdown();
}

#[test]
fn patches_on_a_mixed_wall_disturb_only_their_own_tile() {
    let (dir, plugin) = codecs();
    let first = CodedSource::start(dir.path(), &plugin, "mv05-coded-a");
    let second = CodedSource::start(dir.path(), &plugin, "mv05-coded-b");

    // Tile 2 is compressed; tiles 0 and 1 are raw.
    let wall =
        source::start_growable(&[raw(0), raw(1), first.spec()], 4, None).expect("a mixed wall");
    wait_until_running(&wall, "before the compressed patch");
    run_for(&wall, Duration::from_millis(400));

    let before: Vec<Undisturbed> = wall.streams().iter().map(|s| undisturbed(s)).collect();
    let frames_before: Vec<u64> = wall.streams().iter().map(|s| frames(s)).collect();
    let handles: Vec<Arc<RunningSource>> = wall.streams().to_vec();

    // **Patch the compressed tile**, which is what MV-03 refused by name.
    let patched_at = Instant::now();
    let after_patch = wall
        .patch(&[raw(0), raw(1), second.spec()])
        .expect("a compressed tile is patched onto a live wall");
    let coded_patch_took = patched_at.elapsed();

    // Identity before any counter: the raw tiles must be the *same*
    // sessions, not new ones configured the same way.
    for tile in [0usize, 1] {
        assert!(
            Arc::ptr_eq(&handles[tile], &after_patch.streams()[tile]),
            "raw tile {tile} was rebuilt by a patch of the compressed tile"
        );
    }
    assert!(
        !Arc::ptr_eq(&handles[2], &after_patch.streams()[2]),
        "the compressed tile was supposed to change and did not"
    );
    assert_one_tap(&after_patch, "after a compressed patch");

    wait_until_running(&after_patch, "after the compressed patch");
    run_for(&after_patch, Duration::from_millis(400));

    let after: Vec<Undisturbed> = after_patch
        .streams()
        .iter()
        .map(|s| undisturbed(s))
        .collect();
    let frames_after: Vec<u64> = after_patch.streams().iter().map(|s| frames(s)).collect();
    for tile in [0usize, 1] {
        assert_eq!(
            after[tile], before[tile],
            "raw tile {tile} was disturbed by a patch of the compressed tile: {:?} became {:?}",
            before[tile], after[tile]
        );
        assert!(
            frames_after[tile] > frames_before[tile],
            "raw tile {tile} stopped delivering across a patch of the compressed tile"
        );
    }
    until_collected(
        &after_patch,
        &[0, 1],
        "the raw tiles after a patch of the compressed tile",
    );
    assert!(
        frames_after[2] > 0,
        "the patched compressed tile never showed its new stream"
    );

    // **Now the other direction**: patch a raw tile, and the compressed one
    // must be the one left alone. This is the half a wall of mixed tiles
    // needs and that no raw-only test can state.
    let coded_handle = Arc::clone(&after_patch.streams()[2]);
    let coded_before = undisturbed(&after_patch.streams()[2]);
    let coded_frames_before = frames(&after_patch.streams()[2]);

    let patched_at = Instant::now();
    let after_raw = after_patch
        .patch(&[raw(9), raw(1), second.spec()])
        .expect("a raw tile is patched beside a compressed one");
    let raw_patch_took = patched_at.elapsed();

    assert!(
        Arc::ptr_eq(&coded_handle, &after_raw.streams()[2]),
        "the compressed tile was rebuilt by a patch of a raw tile — a compressed tile is a tile, \
         and an untouched one keeps its running session"
    );
    assert_one_tap(&after_raw, "after a raw patch beside a compressed tile");

    wait_until_running(&after_raw, "after the raw patch");
    run_for(&after_raw, Duration::from_millis(400));

    assert_eq!(
        undisturbed(&after_raw.streams()[2]),
        coded_before,
        "the compressed tile was disturbed by a patch of a raw tile"
    );
    assert!(
        frames(&after_raw.streams()[2]) > coded_frames_before,
        "the compressed tile stopped delivering when a raw tile was patched"
    );
    until_collected(
        &after_raw,
        &[2],
        "the compressed tile after a raw tile was patched",
    );

    eprintln!(
        "  compressed patch {:.3} ms, raw patch beside it {:.3} ms; compressed tile {} -> {} \
         frames across the raw patch",
        coded_patch_took.as_secs_f64() * 1000.0,
        raw_patch_took.as_secs_f64() * 1000.0,
        coded_frames_before,
        frames(&after_raw.streams()[2]),
    );

    after_raw.shutdown();
}

#[test]
fn patching_one_compressed_tile_leaves_another_compressed_one_undisturbed() {
    let (dir, plugin) = codecs();
    let left = CodedSource::start(dir.path(), &plugin, "mv05-left");
    let right = CodedSource::start(dir.path(), &plugin, "mv05-right");
    let replacement = CodedSource::start(dir.path(), &plugin, "mv05-replacement");

    // Coded beside coded: two decoders, two plugin instances and two frame
    // pools on one tap, where a patch of one has to stay the other's
    // business entirely.
    //
    // Tile 0 is raw because a wall of *only* compressed tiles cannot open a
    // shared tap at all today — the gap
    // `a_set_of_only_compressed_streams_falls_back_to_a_tap_each` pins and
    // MV-05's SESSION-NOTES size. Tiles 1 and 2 are the pair under test.
    let wall = source::start_growable(&[raw(0), left.spec(), right.spec()], 4, None)
        .expect("a wall with two compressed tiles on it");
    wait_until_running(&wall, "before the patch");
    run_for(&wall, Duration::from_millis(400));
    assert_one_tap(&wall, "two compressed tiles beside a raw one");
    assert_eq!(wall.session_count(), 3, "three tiles, three sessions");

    let before = undisturbed(&wall.streams()[1]);
    let frames_before = frames(&wall.streams()[1]);
    let kept = Arc::clone(&wall.streams()[1]);

    let patched_at = Instant::now();
    let patched = wall
        .patch(&[raw(0), left.spec(), replacement.spec()])
        .expect("one compressed tile is patched beside another");
    let patch_took = patched_at.elapsed();
    assert!(
        Arc::ptr_eq(&kept, &patched.streams()[1]),
        "a compressed tile was rebuilt when a *different* compressed tile was patched"
    );
    assert_one_tap(&patched, "after a coded-beside-coded patch");

    wait_until_running(&patched, "after the patch");
    run_for(&patched, Duration::from_millis(400));

    assert_eq!(
        undisturbed(&patched.streams()[1]),
        before,
        "a compressed tile was disturbed when its compressed neighbour was patched"
    );
    assert!(
        frames(&patched.streams()[1]) > frames_before,
        "a compressed tile stopped delivering when its compressed neighbour was patched"
    );
    until_collected(
        &patched,
        &[1],
        "a compressed tile after its compressed neighbour was patched",
    );
    assert!(
        frames(&patched.streams()[2]) > 0,
        "the patched compressed tile never showed its new stream"
    );

    eprintln!(
        "  coded beside coded in {:.3} ms: untouched compressed tile {} -> {} frames, patched one \
         {} frames on its new stream",
        patch_took.as_secs_f64() * 1000.0,
        frames_before,
        frames(&patched.streams()[1]),
        frames(&patched.streams()[2]),
    );

    patched.shutdown();
}

#[test]
fn ten_alternating_patches_of_a_compressed_tile_leak_nothing() {
    // The R-35 spirit applied to flows, with a compressed tile in the loop:
    // a wall routed all afternoon must come back to where it started. A
    // patch that consumed a slot every time, or left a decoding session
    // running, would run out during a show — and would do it slowly enough
    // that nobody would connect it to the routing.
    let (dir, plugin) = codecs();
    let coded = CodedSource::start(dir.path(), &plugin, "mv05-alternating");

    let wall = source::start_growable(&[raw(0), coded.spec()], 4, None)
        .expect("a raw tile and a coded one");
    wait_until_running(&wall, "before the patches");

    let headroom = wall
        .join_headroom()
        .expect("a growable wall says its headroom");
    let sessions = wall.session_count();
    assert_eq!(sessions, 2, "two tiles, two sessions");

    let mut showing = wall;
    for round in 0..10 {
        // Alternate tile 1 between the compressed stream and a raw one, so
        // every round is a real join *and* a real leave on both paths
        // rather than a no-op the matcher skips. The compressed source
        // keeps sending while nothing is bound to its port; the kernel
        // refuses those datagrams and the sender counts them, which is
        // what "nobody is watching" looks like.
        let second = if round % 2 == 0 { raw(9) } else { coded.spec() };
        showing = showing
            .patch(&[raw(0), second])
            .unwrap_or_else(|e| panic!("patch {round}: {e}"));
        run_for(&showing, Duration::from_millis(80));

        assert_eq!(
            showing.session_count(),
            sessions,
            "after {} patches the engine is running {} sessions instead of {sessions} — a \
             retired tile's session was left running, and a compressed one holds a decoder",
            round + 1,
            showing.session_count()
        );
        assert_eq!(
            showing.join_headroom(),
            Some(headroom),
            "after {} patches the wall has {:?} slots left instead of {headroom} — slots are not \
             being reused, so a long show would run out of them",
            round + 1,
            showing.join_headroom()
        );
        assert_eq!(
            showing.rx_thread_count(),
            1,
            "after {} patches the wall is on {} RX threads",
            round + 1,
            showing.rx_thread_count()
        );
    }

    eprintln!(
        "  ten alternating raw/compressed patches: {} sessions, {} free slots and {} RX thread \
         throughout",
        showing.session_count(),
        headroom,
        showing.rx_thread_count()
    );
    wait_until_running(&showing, "after ten patches");
    showing.shutdown();
}

/// The loopback interface these walls receive on.
///
/// Named rather than left `Default` because RX-01's flow-less tap belongs
/// to one interface and a join is placed by matching its name. On a host
/// that can open a BPF tap this is the tap's interface; on one that
/// cannot (no `access_bpf`, or any non-Darwin host) the thread falls back
/// to the socket path and the name is simply unused — the assertions
/// below hold either way, which is the point of naming it.
#[cfg(target_os = "macos")]
const LOOPBACK: &str = "lo0";
#[cfg(not(target_os = "macos"))]
const LOOPBACK: &str = "lo";

/// **TR-10: a large-packet stream routed to a wall that opened at the
/// standard size lands.** The wall's capture was sized for standard
/// packets before anything was routed, and the engine refuses a flow
/// whose datagrams would not fit rather than truncate them — so this
/// patch used to be refused. It joins a second capture, opened for it,
/// beside a standard tile that stays on the first; and ten routes of it
/// leak no slot of that second capture (it has four).
#[test]
fn a_large_packet_stream_routed_to_a_standard_wall_lands_beside_a_standard_one() {
    let (dir, plugin) = codecs();
    let standard = CodedSource::start(dir.path(), &plugin, "tr10-standard");
    let large = CodedSource::start_large(dir.path(), &plugin, "tr10-large");
    match large.spec() {
        SourceSpec::Live { sdp: Some(sdp), .. } => {
            assert!(sdp.text.contains("MAXUDP=8020"), "{}", sdp.text)
        }
        other => panic!("a live spec: {other:?}"),
    }

    let wall = source::start_growable(&[], 4, Some(LOOPBACK)).expect("an empty wall opens");
    assert_eq!(wall.rx_thread_count(), 1, "an empty wall opens one capture");

    let mut showing = wall
        .patch(&[standard.spec_on(LOOPBACK), large.spec_on(LOOPBACK)])
        .expect("a large-packet stream routed to a standard wall lands");
    wait_until_running(&showing, "a standard tile beside a large-packet one");
    assert_eq!(
        showing.rx_thread_count(),
        2,
        "the large stream has a capture of its own size, and only one"
    );
    assert_eq!(showing.session_count(), 2);

    for round in 0..10 {
        showing = showing
            .patch(&[standard.spec_on(LOOPBACK)])
            .unwrap_or_else(|e| panic!("round {round}: unrouting the large stream: {e}"));
        showing = showing
            .patch(&[standard.spec_on(LOOPBACK), large.spec_on(LOOPBACK)])
            .unwrap_or_else(|e| panic!("round {round}: routing the large stream again: {e}"));
    }
    wait_until_running(&showing, "after ten routes of the large stream");
    assert_eq!(showing.rx_thread_count(), 2, "no capture per route");
    assert_eq!(showing.session_count(), 2, "no session left behind");
    assert_eq!(
        showing.join_headroom(),
        Some(3),
        "the standard capture's slots are untouched by the large stream"
    );
    showing.shutdown();
}

#[test]
fn a_set_of_only_compressed_streams_shares_one_tap() {
    // **RX-01 closing the first half of MV-05's gap.**
    //
    // A growable RX thread used to need a socket set to open at all — a
    // tap belongs to an interface and a flow-less thread had never been
    // told one — so a set with no *uncompressed* stream had nothing to
    // open the shared tap with, and every compressed stream fell back to
    // a session and a tap of its own. That is MV-02's behaviour, right
    // for a standalone compressed viewer and wrong for nine compressed
    // tiles: M4-08 measured a tap per flow at 37.6% loss.
    //
    // `RxConfig::tap_interface` is the missing fact. A wall that names
    // its interface opens one flow-less tap and both compressed tiles
    // join it, so the counts below are the proof: two sessions, one RX
    // thread, every tile naming a flow of it.
    let (dir, plugin) = codecs();
    let first = CodedSource::start(dir.path(), &plugin, "rx01-alone-a");
    let second = CodedSource::start(dir.path(), &plugin, "rx01-alone-b");

    let wall = source::start_growable(
        &[first.spec_on(LOOPBACK), second.spec_on(LOOPBACK)],
        4,
        Some(LOOPBACK),
    )
    .expect("an all-compressed wall starts");
    wait_until_running(&wall, "an all-compressed set");

    assert_eq!(
        wall.rx_thread_count(),
        1,
        "an all-compressed wall must share one RX thread, not take a tap each"
    );
    assert_eq!(wall.session_count(), 2, "one session per compressed tile");
    assert!(
        wall.streams().iter().all(|stream| stream.flow().is_some()),
        "every compressed tile must name a flow of the shared thread"
    );

    // And the patch that used to be refused for want of a shared thread
    // now lands on it — which is what a wall is for.
    let patched = wall
        .patch(&[first.spec_on(LOOPBACK)])
        .expect("an all-compressed wall takes a patch");
    wait_until_running(&patched, "after patching an all-compressed wall");
    assert_eq!(
        patched.rx_thread_count(),
        1,
        "the patch must land on the thread that was already open"
    );
    assert_eq!(patched.session_count(), 1, "one tile, one session");

    eprintln!(
        "  all-compressed set: {} sessions, {} shared RX thread(s) — one tap",
        patched.session_count(),
        patched.rx_thread_count(),
    );

    patched.shutdown();
}

#[test]
fn an_all_empty_wall_takes_its_first_routed_stream() {
    // **RX-01 closing the half that bites an operator.**
    //
    // An all-tiles-empty wall is legal (MV-01) and is exactly the state a
    // multiviewer started with `--layout` and no `--sdp` sits in, waiting
    // for a controller. It used to open no shared RX thread — there was
    // no interface to tap — so the *first* stream routed to it was
    // refused with "this stream set cannot be patched". The one wall
    // whose entire purpose is to be patched was the one wall that could
    // not be.
    //
    // Now the interface it knows about itself is enough: the tap opens
    // empty, filtered to nothing, and the first patch widens it.
    let (dir, plugin) = codecs();
    let source = CodedSource::start(dir.path(), &plugin, "rx01-empty-wall");

    let wall = source::start_growable(&[], 4, Some(LOOPBACK)).expect("an all-empty wall starts");
    assert!(wall.is_empty(), "nothing is showing yet");
    assert_eq!(wall.session_count(), 0, "and no session is running");
    assert_eq!(
        wall.rx_thread_count(),
        1,
        "but the tap is open and waiting — that is the whole of RX-01"
    );

    let showing = wall
        .patch(&[source.spec_on(LOOPBACK)])
        .expect("an empty wall takes the first stream routed to it");
    wait_until_running(&showing, "the first tile routed onto an empty wall");

    assert_eq!(showing.session_count(), 1, "the routed stream is running");
    assert_eq!(
        showing.rx_thread_count(),
        1,
        "and it joined the tap that was already open rather than building a second"
    );
    assert!(
        showing.streams()[0].flow().is_some(),
        "the first tile must name a flow of the shared thread"
    );
    // A picture, not just a session: the tile has to actually be
    // delivering frames.
    let frames = showing.streams()[0].stats().frames_completed;
    assert!(frames > 0, "the routed tile delivered no frame at all");

    // And the round trip an operator actually makes: take the wall back
    // to empty, then route something in again.
    //
    // The second route is the assertion that means anything. A count of
    // RX threads is a count of *handles* — it would still say one over a
    // thread that had exited — so the only honest way to ask whether the
    // tap is still there is to use it.
    let emptied = showing
        .patch(&[])
        .expect("an empty wall can be emptied again");
    assert!(emptied.is_empty(), "nothing is showing");
    assert_eq!(emptied.session_count(), 0, "the session was given back");

    let again = emptied
        .patch(&[source.spec_on(LOOPBACK)])
        .expect("a wall emptied back to nothing can still be routed to");
    wait_until_running(&again, "routed in a second time");
    assert_eq!(again.session_count(), 1);
    assert_eq!(
        again.rx_thread_count(),
        1,
        "the second route must land on the same thread as the first"
    );
    assert!(
        again.streams()[0].stats().frames_completed > 0,
        "the second route delivered no frame"
    );

    eprintln!("  empty wall: routed in ({frames} frames), out, and in again — one tap throughout");

    again.shutdown();
}

// ---------------------------------------------------------------------
// MV-28: one source on two tiles
// ---------------------------------------------------------------------

/// An **uncompressed** live source on loopback that several tiles can all
/// name — a [`SyntheticSender`] aimed at a free port, described by its own
/// SDP. A `SourceSpec::Synthetic` will not do here: each one starts a
/// generator of its own, so two of them are two sources however alike.
struct RawSource {
    _generator: SyntheticSender,
    sdp: String,
    port: u16,
}

impl RawSource {
    fn start() -> Self {
        let port = synthetic::free_port().expect("a free port");
        let generator =
            SyntheticSender::spawn(port, WIDTH, HEIGHT, FPS, 0.0).expect("the raw sender starts");
        Self {
            sdp: generator.sdp(),
            _generator: generator,
            port,
        }
    }

    fn spec_on(&self, iface: &str) -> SourceSpec {
        SourceSpec::Live {
            sdp: Some(SdpInput {
                what: format!("the raw sender on port {}", self.port),
                text: self.sdp.clone(),
                name: None,
            }),
            addr: None,
            port: None,
            width: None,
            height: None,
            payload_type: None,
            iface: Some(iface.to_string()),
            codec_dir: None,
        }
    }
}

/// Every tile of `wall` names the same flow of its one RX thread: one
/// source, one flow, a consumer per tile — not a flow per tile, which on a
/// BPF tap is a second route that never receives (MV-26's finding).
fn assert_one_flow(wall: &RunningSources, tiles: &[usize], what: &str) {
    assert_eq!(wall.rx_thread_count(), 1, "{what}: one tap");
    let flows: Vec<_> = tiles
        .iter()
        .map(|&tile| wall.streams()[tile].flow())
        .collect();
    assert!(
        flows[0].is_some() && flows.iter().all(|flow| *flow == flows[0]),
        "{what}: the tiles of one source are on flows {flows:?} — one flow with a consumer per \
         tile is the only shape every tile receives on"
    );
}

/// Where a test's wall receives, and whether its tiles' damage counters
/// can be read as "undisturbed".
#[derive(Clone, Copy)]
struct Wall<'a> {
    /// Tiles the wall opens with ahead of the ones under test — a raw
    /// tile on the socket path is what gives a wall that names no
    /// interface its shared thread (MV-05's arrangement).
    anchor: &'a [SourceSpec],
    iface: Option<&'a str>,
    /// False for a compressed stream on `lo0`'s tap, which damages about
    /// one frame in three on `main` with no tile beside it and no RX drop
    /// counter moving (found in MV-28, recorded for the architect): its
    /// counters move whatever a neighbour does, so there delivery is all
    /// that is checked. The packet-level gap check for the tap is
    /// `lunalux-net`'s `live_fan_out`.
    counters_mean_something: bool,
}

/// **The brief's test**: a source patched to tile 1, then to tile 2 — both
/// deliver, and tile 1 never notices; tile 1 is routed elsewhere — tile 2
/// never notices. Then the wall comes back to its headroom.
fn a_source_patched_onto_a_second_tile_reaches_both(
    wall_on: Wall<'_>,
    source: &SourceSpec,
    elsewhere: &SourceSpec,
    what: &str,
) {
    let with = |tiles: &[SourceSpec]| -> Vec<SourceSpec> {
        wall_on.anchor.iter().chain(tiles).cloned().collect()
    };
    let (t1, t2) = (wall_on.anchor.len(), wall_on.anchor.len() + 1);
    let strict = wall_on.counters_mean_something;

    let wall = source::start_growable(&with(&[]), 4, wall_on.iface).expect("a wall opens");
    let headroom = wall.join_headroom();

    let one = wall
        .patch(&with(std::slice::from_ref(source)))
        .expect("tile 1 is routed");
    wait_until_running(&one, &format!("{what}: tile 1 alone"));
    run_for(&one, Duration::from_millis(300));
    let headroom_with_one = one.join_headroom();
    let tile1 = Arc::clone(&one.streams()[t1]);
    let tile1_before = undisturbed(&tile1);
    let tile1_frames = frames(&tile1);

    // **Tile 2 is routed to the same source.**
    let patched_at = Instant::now();
    let two = one
        .patch(&with(&[source.clone(), source.clone()]))
        .expect("tile 2 is routed to the source tile 1 shows");
    let join_took = patched_at.elapsed();
    assert!(
        Arc::ptr_eq(&tile1, &two.streams()[t1]),
        "{what}: tile 1 was rebuilt when tile 2 was routed to its source"
    );
    assert_one_flow(&two, &[t1, t2], &format!("{what}: two tiles"));
    assert_eq!(
        two.join_headroom(),
        headroom_with_one,
        "{what}: a second tile on a running source spends no slot"
    );

    wait_until_running(&two, &format!("{what}: two tiles"));
    until_collected(&two, &[t1, t2], &format!("{what}: both tiles"));
    run_for(&two, Duration::from_millis(400));
    if strict {
        assert_eq!(
            undisturbed(&two.streams()[t1]),
            tile1_before,
            "{what}: tile 1 was disturbed when tile 2 joined its source"
        );
    }
    assert!(
        frames(&two.streams()[t1]) > tile1_frames,
        "{what}: tile 1 stopped delivering when tile 2 joined its source"
    );
    let tile2_at_join = frames(&two.streams()[t2]);
    run_for(&two, Duration::from_millis(300));
    assert!(
        frames(&two.streams()[t2]) > tile2_at_join,
        "{what}: tile 2 delivered a frame and then stopped — MV-26's 236 frames, then 0"
    );

    // **Tile 1 is routed away.** Tile 2 must not notice.
    let tile2 = Arc::clone(&two.streams()[t2]);
    let tile2_before = undisturbed(&tile2);
    let tile2_frames = frames(&tile2);
    let moved = two
        .patch(&with(&[elsewhere.clone(), source.clone()]))
        .expect("tile 1 is routed elsewhere");
    assert!(
        Arc::ptr_eq(&tile2, &moved.streams()[t2]),
        "{what}: tile 2 was rebuilt when tile 1 left their source"
    );
    wait_until_running(&moved, &format!("{what}: tile 1 moved"));
    until_collected(&moved, &[t2], &format!("{what}: tile 2 after tile 1 left"));
    run_for(&moved, Duration::from_millis(400));
    if strict {
        assert_eq!(
            undisturbed(&moved.streams()[t2]),
            tile2_before,
            "{what}: tile 2 was disturbed when tile 1 left their source (MV-03)"
        );
    }
    assert!(
        frames(&moved.streams()[t2]) > tile2_frames,
        "{what}: tile 2 stopped delivering when tile 1 left their source"
    );

    eprintln!(
        "  {what}: tile 2 joined tile 1's source in {:.3} ms; tile 1 {} -> {} frames across it; \
         tile 2 {} -> {} frames across tile 1 leaving",
        join_took.as_secs_f64() * 1000.0,
        tile1_frames,
        frames(&tile1),
        tile2_frames,
        frames(&moved.streams()[t2]),
    );

    let emptied = moved.patch(&with(&[])).expect("the wall is emptied");
    assert_eq!(emptied.session_count(), wall_on.anchor.len());
    assert_eq!(
        emptied.join_headroom(),
        headroom,
        "{what}: the wall did not come back to its headroom"
    );
    emptied.shutdown();
}

/// **The acceptance's shape, on loopback**: a 2×2 wall that opens with one
/// source on all four tiles delivers on every one — and unpatching one of
/// them leaves the other three running, the same sessions.
fn a_wall_opened_with_one_source_on_four_tiles_shows_it_on_all(
    wall_on: Wall<'_>,
    source: &SourceSpec,
    what: &str,
) {
    let with = |count: usize| -> Vec<SourceSpec> {
        wall_on
            .anchor
            .iter()
            .cloned()
            .chain(std::iter::repeat_n(source.clone(), count))
            .collect()
    };
    let first = wall_on.anchor.len();
    let tiles: Vec<usize> = (first..first + 4).collect();

    let wall = source::start_growable(&with(4), 4, wall_on.iface).expect("a 2×2 wall opens");
    wait_until_running(&wall, &format!("{what}: one source on four tiles"));
    until_collected(&wall, &tiles, &format!("{what}: all four tiles"));
    assert_one_flow(&wall, &tiles, &format!("{what}: four tiles"));

    run_for(&wall, Duration::from_millis(300));
    let kept: Vec<Arc<RunningSource>> = wall.streams()[first..first + 3].to_vec();
    let before: Vec<Undisturbed> = kept.iter().map(|s| undisturbed(s)).collect();
    let frames_before: Vec<u64> = kept.iter().map(|s| frames(s)).collect();

    // One tile is unpatched; by position, the fourth session goes.
    let three = wall.patch(&with(3)).expect("one tile of four is unpatched");
    for (tile, stream) in kept.iter().enumerate() {
        assert!(
            Arc::ptr_eq(stream, &three.streams()[first + tile]),
            "{what}: tile {tile} was rebuilt when another tile left the source"
        );
    }
    until_collected(&three, &tiles[..3], &format!("{what}: three tiles left"));
    run_for(&three, Duration::from_millis(400));
    for (tile, stream) in kept.iter().enumerate() {
        if wall_on.counters_mean_something {
            assert_eq!(
                undisturbed(stream),
                before[tile],
                "{what}: tile {tile} was disturbed when another tile left the source"
            );
        }
        assert!(
            frames(stream) > frames_before[tile],
            "{what}: tile {tile} stopped delivering when another tile left the source"
        );
    }
    eprintln!(
        "  {what}: four tiles on one flow, frames {:?}; three after one left, frames {:?}",
        frames_before,
        kept.iter().map(|s| frames(s)).collect::<Vec<_>>(),
    );
    three.shutdown();
}

/// On `lo0`'s tap where this host can open one — the backend MV-26 found
/// the bug on — and on the socket path otherwise.
const ON_THE_TAP: Wall<'static> = Wall {
    anchor: &[],
    iface: Some(LOOPBACK),
    counters_mean_something: true,
};

#[test]
fn a_raw_source_patched_onto_a_second_tile_reaches_both() {
    let source = RawSource::start();
    let elsewhere = RawSource::start();
    a_source_patched_onto_a_second_tile_reaches_both(
        ON_THE_TAP,
        &source.spec_on(LOOPBACK),
        &elsewhere.spec_on(LOOPBACK),
        "raw",
    );
}

#[test]
fn a_wall_opened_with_one_raw_source_on_four_tiles_shows_it_on_all() {
    let source = RawSource::start();
    a_wall_opened_with_one_source_on_four_tiles_shows_it_on_all(
        ON_THE_TAP,
        &source.spec_on(LOOPBACK),
        "raw",
    );
}

#[test]
fn a_compressed_source_patched_onto_a_second_tile_reaches_both() {
    let (dir, plugin) = codecs();
    let source = CodedSource::start(dir.path(), &plugin, "mv28-source");
    let elsewhere = CodedSource::start(dir.path(), &plugin, "mv28-elsewhere");
    let anchor = [raw(0)];
    let on_sockets = Wall {
        anchor: &anchor,
        iface: None,
        counters_mean_something: true,
    };
    a_source_patched_onto_a_second_tile_reaches_both(
        on_sockets,
        &source.spec(),
        &elsewhere.spec(),
        "compressed",
    );
    let on_the_tap = Wall {
        counters_mean_something: false,
        ..ON_THE_TAP
    };
    a_source_patched_onto_a_second_tile_reaches_both(
        on_the_tap,
        &source.spec_on(LOOPBACK),
        &elsewhere.spec_on(LOOPBACK),
        "compressed on the tap",
    );
}

#[test]
fn a_wall_opened_with_one_compressed_source_on_four_tiles_shows_it_on_all() {
    let (dir, plugin) = codecs();
    let source = CodedSource::start(dir.path(), &plugin, "mv28-four");
    let anchor = [raw(0)];
    let on_sockets = Wall {
        anchor: &anchor,
        iface: None,
        counters_mean_something: true,
    };
    a_wall_opened_with_one_source_on_four_tiles_shows_it_on_all(
        on_sockets,
        &source.spec(),
        "compressed",
    );
    let on_the_tap = Wall {
        counters_mean_something: false,
        ..ON_THE_TAP
    };
    a_wall_opened_with_one_source_on_four_tiles_shows_it_on_all(
        on_the_tap,
        &source.spec_on(LOOPBACK),
        "compressed on the tap",
    );
}
