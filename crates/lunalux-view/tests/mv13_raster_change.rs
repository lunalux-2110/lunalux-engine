//! MV-13's other half: the session layer must actually deliver the new
//! geometry once a routed stream's raster changes, or there is nothing for
//! `advance_picture`'s per-frame resize (checked at the GPU layer by
//! `app::raster_change_tests`) to react to.
//!
//! The owner's bench report: a test pattern already patched to the
//! multiviewer stopped, came back as 720p, and the tile stayed the old
//! 1080p shape with the picture inset in a corner of it — a fresh route to
//! 720p never looks like that. The one way this codebase can honestly
//! represent "the stream's raster changed" is a new route: RFC 4175 carries
//! no width in-band, so a receiver cannot infer a raster change from the
//! wire without a new SDP, and this project's `Sender`/`Session` accept a
//! geometry once, at construction, for exactly that reason (see
//! `frame-model.md`). A patch to a differently-sized spec is that new
//! route, and this is the check that it really does swap in a session
//! reporting the new geometry — on the very same tile, twice in a row, the
//! brief's own repro: 1080p, then 720p, then 1080p again.

use std::time::{Duration, Instant};

use lunalux_view::source::{self, SourceSpec};

/// Scaled down from real 1080p/720p by the same factor, so both keep their
/// broadcast aspect ratio (16:9) while staying well inside what loopback
/// UDP carries reliably — M4-08 and MV-01 both recorded that `lo0` cannot
/// carry 1080p60 at rate, and a geometry check has no reason to find that
/// noise instead of what it is looking for.
const P1080: (u32, u32) = (192, 108);
const P720: (u32, u32) = (128, 72);

fn synthetic((width, height): (u32, u32)) -> SourceSpec {
    SourceSpec::Synthetic {
        width,
        height,
        fps: 30,
        drift_ppm: 0.0,
    }
}

fn wait_for_geometry(sources: &source::RunningSources, tile: usize, what: &str) -> (u32, u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(frame) = sources.streams()[tile].frames().try_recv() {
            return (frame.width, frame.height);
        }
        assert!(
            Instant::now() < deadline,
            "{what}: no frame arrived in time"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_tile_patched_to_a_new_raster_reports_it_like_a_fresh_route_each_time() {
    let wall =
        source::start_growable(&[synthetic(P1080)], 4, None).expect("a one-tile wall starts");
    assert_eq!(
        wait_for_geometry(&wall, 0, "the first route"),
        P1080,
        "a fresh route did not report its own geometry"
    );

    // "it stops, and becomes 720p": the same tile, re-routed to a
    // differently-shaped stream — the only way this codebase can represent
    // that event (see the module docs).
    let stopped_and_720p = wall
        .patch(&[synthetic(P720)])
        .expect("re-routing the tile to 720p");
    assert_eq!(
        wait_for_geometry(&stopped_and_720p, 0, "after becoming 720p"),
        P720,
        "the tile kept reporting the old raster after being patched to a smaller one — this \
         is the bug the owner saw: a tile that does not resize, and instead insets the new \
         picture inside the old shape"
    );

    // "and then starts again", back at 1080p — the brief's round trip.
    let resumed = stopped_and_720p
        .patch(&[synthetic(P1080)])
        .expect("re-routing the tile back to 1080p");
    assert_eq!(
        wait_for_geometry(&resumed, 0, "after resuming at 1080p"),
        P1080,
        "the tile did not return to reporting 1080p after being patched back to it"
    );

    // And it really is the *fresh-route* geometry, not a coincidence of
    // this test's numbers: an independent wall opened straight at 1080p
    // reports the same thing a patched-back tile does.
    let fresh =
        source::start_growable(&[synthetic(P1080)], 1, None).expect("a fresh 1080p wall starts");
    assert_eq!(
        wait_for_geometry(&fresh, 0, "a fresh route"),
        wait_for_geometry(&resumed, 0, "the resumed tile, once more"),
        "a tile resumed at 1080p reports different geometry than a fresh route to 1080p"
    );

    fresh.shutdown();
    resumed.shutdown();
}
