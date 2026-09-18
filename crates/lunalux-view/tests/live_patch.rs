//! MV-03's acceptance, at the layer where it can be measured without a
//! person watching a wall: **patching one tile disturbs no other tile.**
//!
//! MV-01 shipped the honest version of this and said what it cost — a
//! patch replaced the whole engine, so every tile already showing
//! something went dark for a moment and two taps briefly existed. The
//! claim here is that it no longer does, and the way to check a claim
//! about *not* disturbing something is to watch the things that were
//! supposed to be left alone, across the moment.
//!
//! So every assertion below is a before/after on the **neighbours**:
//!
//! - their frame counters keep climbing (they did not stall),
//! - their damage, loss and drop counters do not move (they did not
//!   blink),
//! - their sessions are the *same sessions* (they were not rebuilt
//!   identically, which would pass a counter check by accident if the
//!   counters were read after a restart).
//!
//! The last one is the one that makes the others mean something, and it
//! is checked by identity — `Arc::ptr_eq` on the stream handle — rather
//! than by inference.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_view::source::{self, RunningSource, RunningSources, SourceSpec};

/// Small and slow: this measures whether a patch disturbs a neighbour,
/// and 1080p60 on loopback measures how much loopback can carry. M4-08
/// and MV-01 both recorded that `lo0` cannot carry 1080p60 at rate, and a
/// test that inherited that noise could not tell a patch's disturbance
/// from the platform's.
const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const FPS: u32 = 30;

/// A stream this file can tell apart from the others.
///
/// **Every tile gets a distinct one**, and that is deliberate: with
/// identical specs a patch cannot distinguish one running session from
/// another, so a test built on them could not say *which* session
/// survived — only that some did. Distinct geometries make "tile 2 kept
/// its own session" a checkable claim instead of a hopeful one.
fn synthetic(tag: u32) -> SourceSpec {
    SourceSpec::Synthetic {
        width: WIDTH,
        height: HEIGHT + tag * 2,
        fps: FPS,
        drift_ppm: 0.0,
    }
}

/// Everything about one tile that a patch must not move.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Undisturbed {
    damaged: u64,
    lost: u64,
    loss_events: u64,
    dropped_consumer: u64,
    dropped_no_buffer: u64,
}

fn undisturbed(stream: &RunningSource) -> Undisturbed {
    let stats = stream.stats();
    Undisturbed {
        damaged: stats.frames_damaged,
        lost: stats.packets_lost,
        loss_events: stats.loss_events,
        dropped_consumer: stats.frames_dropped_consumer,
        dropped_no_buffer: stats.frames_dropped_no_buffer,
    }
}

fn frames(stream: &RunningSource) -> u64 {
    stream.stats().frames_completed
}

/// Drain every stream for a while, so the wall is actually running rather
/// than merely started. A consumer that never reads makes the session
/// count evictions, which would show up as the very disturbance this file
/// is looking for.
fn run_for(sources: &RunningSources, how_long: Duration) {
    let until = Instant::now() + how_long;
    while Instant::now() < until {
        for stream in sources.streams() {
            while stream.frames().try_recv().is_some() {}
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Wait until every stream has completed at least one frame, so a
/// measurement never starts before the wall is up.
fn wait_until_running(sources: &RunningSources, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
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

#[test]
fn patching_one_tile_leaves_the_others_completely_undisturbed() {
    let wall = source::start_growable(&[synthetic(0), synthetic(1), synthetic(2)], 4, None)
        .expect("a three-tile wall starts");
    assert_eq!(wall.streams().len(), 3);
    wait_until_running(&wall, "before the patch");
    run_for(&wall, Duration::from_millis(500));

    // The neighbours, as they stand. Tile 1 is the one being patched.
    let before: Vec<Undisturbed> = wall.streams().iter().map(|s| undisturbed(s)).collect();
    let frames_before: Vec<u64> = wall.streams().iter().map(|s| frames(s)).collect();
    let handles: Vec<Arc<RunningSource>> = wall.streams().to_vec();

    // **The patch**: tile 1 gets a different stream; tiles 0 and 2 are
    // asked for exactly what they are already showing.
    let patched_at = Instant::now();
    let after_patch = wall
        .patch(&[synthetic(0), synthetic(9), synthetic(2)])
        .expect("a tile is patched");
    let patch_took = patched_at.elapsed();
    assert_eq!(after_patch.streams().len(), 3);

    // **The identity check, before any counter is read.** Tiles 0 and 2
    // must be the *same sessions*, not new ones configured the same way —
    // otherwise every counter assertion below would be comparing a fresh
    // session against an old one and passing for the wrong reason.
    for tile in [0usize, 2] {
        assert!(
            Arc::ptr_eq(&handles[tile], &after_patch.streams()[tile]),
            "tile {tile} was rebuilt by a patch that did not name it — the whole point of \
             MV-03 is that an untouched tile keeps its running session"
        );
    }
    assert!(
        !Arc::ptr_eq(&handles[1], &after_patch.streams()[1]),
        "tile 1 was supposed to change and did not"
    );

    wait_until_running(&after_patch, "after the patch");
    run_for(&after_patch, Duration::from_millis(500));

    let after: Vec<Undisturbed> = after_patch
        .streams()
        .iter()
        .map(|s| undisturbed(s))
        .collect();
    let frames_after: Vec<u64> = after_patch.streams().iter().map(|s| frames(s)).collect();

    eprintln!(
        "  patch of tile 1 took {:.3} ms; tile 0 {} -> {} frames, tile 2 {} -> {} frames; \
         tile 1 {} frames on its new stream",
        patch_took.as_secs_f64() * 1000.0,
        frames_before[0],
        frames_after[0],
        frames_before[2],
        frames_after[2],
        frames_after[1],
    );

    for tile in [0usize, 2] {
        assert_eq!(
            after[tile], before[tile],
            "tile {tile} was disturbed by a patch of tile 1: {:?} became {:?}",
            before[tile], after[tile]
        );
        assert!(
            frames_after[tile] > frames_before[tile],
            "tile {tile} stopped delivering across the patch: {} frames before, {} after",
            frames_before[tile],
            frames_after[tile]
        );
    }
    assert!(
        frames_after[1] > 0,
        "the patched tile never showed its new stream, so the patch did not take effect"
    );

    after_patch.shutdown();
}

#[test]
fn unpatching_a_tile_to_empty_leaves_the_others_undisturbed_too() {
    let wall = source::start_growable(&[synthetic(0), synthetic(1), synthetic(2)], 4, None)
        .expect("a three-tile wall starts");
    wait_until_running(&wall, "before the unpatch");
    run_for(&wall, Duration::from_millis(400));

    let before: Vec<Undisturbed> = wall.streams().iter().map(|s| undisturbed(s)).collect();
    let frames_before: Vec<u64> = wall.streams().iter().map(|s| frames(s)).collect();
    let handles: Vec<Arc<RunningSource>> = wall.streams().to_vec();

    // Tile 1 is cleared. M6-08's unpatch rules are unchanged by MV-03 —
    // this brief changes *how* a patch lands, never *when* — so what is
    // checked is the same property as above.
    let emptied = wall
        .patch(&[synthetic(0), synthetic(2)])
        .expect("a tile is unpatched to empty");
    assert_eq!(emptied.streams().len(), 2);
    for (slot, original) in [0usize, 1].into_iter().zip([0usize, 2]) {
        assert!(
            Arc::ptr_eq(&handles[original], &emptied.streams()[slot]),
            "tile {original} was rebuilt when a different tile was emptied"
        );
    }

    run_for(&emptied, Duration::from_millis(400));
    let after: Vec<Undisturbed> = emptied.streams().iter().map(|s| undisturbed(s)).collect();
    let frames_after: Vec<u64> = emptied.streams().iter().map(|s| frames(s)).collect();

    for (slot, original) in [0usize, 1].into_iter().zip([0usize, 2]) {
        assert_eq!(
            after[slot], before[original],
            "tile {original} was disturbed when another tile was emptied"
        );
        assert!(
            frames_after[slot] > frames_before[original],
            "tile {original} stopped delivering when another tile was emptied"
        );
    }

    emptied.shutdown();
}

#[test]
fn ten_patches_in_a_row_leak_nothing() {
    // The R-35 spirit applied to flows: a wall routed all afternoon must
    // come back to where it started. A patch that consumed a slot every
    // time, or left the old session running, would run out during a show
    // — and would do it slowly enough that nobody would connect it to the
    // routing.
    let wall = source::start_growable(&[synthetic(0), synthetic(1)], 4, None)
        .expect("a two-tile wall starts");
    wait_until_running(&wall, "before the patches");

    let headroom = wall
        .join_headroom()
        .expect("a growable wall says its headroom");
    let sessions = wall.session_count();
    assert_eq!(sessions, 2, "two tiles, two sessions");

    let mut showing = wall;
    for round in 0..10 {
        // Alternate tile 1 between two streams, so every round is a real
        // join *and* a real leave rather than a no-op the matcher skips.
        let second = if round % 2 == 0 {
            synthetic(9)
        } else {
            synthetic(1)
        };
        showing = showing
            .patch(&[synthetic(0), second])
            .unwrap_or_else(|e| panic!("patch {round}: {e}"));
        run_for(&showing, Duration::from_millis(60));

        assert_eq!(
            showing.session_count(),
            sessions,
            "after {} patches the engine is running {} sessions instead of {sessions} — a \
             retired tile's session was left running",
            round + 1,
            showing.session_count()
        );
        assert_eq!(
            showing.join_headroom(),
            Some(headroom),
            "after {} patches the wall has {:?} slots left instead of {headroom} — slots are \
             not being reused, so a long show would run out of them",
            round + 1,
            showing.join_headroom()
        );
    }

    eprintln!(
        "  ten patches: {} sessions and {} free slots throughout",
        showing.session_count(),
        headroom
    );
    wait_until_running(&showing, "after ten patches");
    showing.shutdown();
}

#[test]
fn dropping_the_snapshot_a_patch_replaced_does_not_take_the_wall_off_the_air() {
    // The bug this exists for, found by reading the teardown after the
    // patch path landed: before MV-03 a retired stream set *was* the old
    // wall — its own engine, its own tap — so the retirement thread shut
    // it down, and that was the point. Now a snapshot shares its engine
    // with the wall that replaced it, and shutting one down would take
    // every tile off the air on the first patch.
    //
    // The sessions whose tiles went away are stopped by `patch` itself,
    // on the patch thread, one at a time. A retired snapshot is only a
    // handful of handles, and letting go of it must do nothing at all.
    let wall = source::start_growable(&[synthetic(0), synthetic(1)], 4, None)
        .expect("a two-tile wall starts");
    wait_until_running(&wall, "before the patch");

    let patched = wall.patch(&[synthetic(0), synthetic(9)]).expect("a patch");
    // Exactly what the retirement thread does with the set it is handed.
    drop(wall);
    run_for(&patched, Duration::from_millis(300));

    let before = frames(&patched.streams()[0]);
    run_for(&patched, Duration::from_millis(300));
    assert!(
        frames(&patched.streams()[0]) > before,
        "the wall stopped delivering when the snapshot it replaced was dropped — a retired \
         snapshot shares the engine and must not shut anything down"
    );
    assert_eq!(
        patched.session_count(),
        2,
        "dropping a retired snapshot stopped sessions the wall is still using"
    );

    // And the real teardown still works with another snapshot alive,
    // which is the case the tool is always in: the patch thread outlives
    // the window, so `shutdown` cannot wait to be the sole owner.
    let still_held = patched.clone();
    patched.shutdown();
    assert_eq!(
        still_held.session_count(),
        0,
        "shutdown left sessions running because another snapshot was alive"
    );
}
