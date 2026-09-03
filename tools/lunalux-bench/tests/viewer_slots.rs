//! M6-08's acceptance, end to end: the operator reshapes this machine's
//! destinations from the Settings panel, and a controller on the network
//! sees the reshape without anything restarting.
//!
//! Two properties are load-bearing and both are pinned here, because they
//! are the two the brief says must survive replacing M6-04's four
//! constants with a setting:
//!
//! 1. **A slot exists before anything is routed to it** (ADR 0018) — the
//!    machine advertises exactly the slots that were declared, and an
//!    empty one is still a destination.
//! 2. **Identity persists per slot name** — grow two slots into four and
//!    the two that kept their names keep their UUIDs, so a controller's
//!    saved route to them is still valid. Rename one and it is a new
//!    resource, which is what `ver_rcv` exists to announce.
//!
//! Everything here runs against a real socket on loopback with no device,
//! no GPU and no window: the page's own HTTP API drives the settings, our
//! own `lunalux-nmos` client stands in for the controller, and a fake
//! process launcher stands in for `viewer-dev` (the same seam
//! `watch_smoke.rs` uses).

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use lunalux_bench::app::App;
use lunalux_bench::launcher::{Binary, LaunchedProcess, LineSink, ProcessLauncher, ProcessState};
use lunalux_nmos::{NmosClient, StreamSource, TcpTransport};

mod support;
use support::{serve_for_test, wait_until};

/// A stream description of the shape `lunalux-pattern` writes — what a
/// controller sends when it routes something here, and what an operator
/// pastes into the panel.
const SDP: &str = "v=0\r\n\
    o=- 1 1 IN IP4 127.0.0.1\r\n\
    s=LunaLux pattern\r\n\
    t=0 0\r\n\
    m=video 5004 RTP/AVP 96\r\n\
    c=IN IP4 239.21.10.1/64\r\n\
    a=rtpmap:96 raw/90000\r\n\
    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
    exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
    a=mediaclk:direct=0\r\n";

/// A second stream, so "fed manually" and "routed here" are visibly
/// different pictures rather than the same one twice.
const OTHER_SDP: &str = "v=0\r\n\
    o=- 2 2 IN IP4 127.0.0.1\r\n\
    s=Pasted by hand\r\n\
    t=0 0\r\n\
    m=video 5006 RTP/AVP 96\r\n\
    c=IN IP4 239.21.10.9/64\r\n\
    a=rtpmap:96 raw/90000\r\n\
    a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1280; height=720; \
    exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
    a=mediaclk:direct=0\r\n";

// ------------------------------------------------------------- the fixture

/// A launcher that opens no window and touches no GPU. A slot being
/// "filled" is this being asked for a process; the test drives the rest.
struct FakeLauncher {
    spawned: Arc<AtomicUsize>,
    /// How many launched processes have not been killed — the count R-35
    /// is about. See [`FakeProcess`] for why dropping one does not
    /// decrement it.
    live: Arc<AtomicUsize>,
    /// The `--sdp` set handed to each spawn, in order, so a test can see
    /// that two filled slots went to *one* process as two streams rather
    /// than to two processes (M4-14).
    sdp_paths: Arc<Mutex<Vec<Vec<String>>>>,
}

/// A stand-in for a real `viewer-dev`, and deliberately one that models
/// the failure R-35 exists to stop: `live` goes up when it is launched and
/// down only when something **kills** it.
///
/// Dropping the handle without killing leaves the count up, because that
/// is exactly what dropping a `std::process::Child` does — the process
/// goes on running, joined to the same multicast groups, with nothing left
/// holding a handle to it. A test that let `Drop` decrement this would
/// pass on the very bug the owner found at 79% CPU on shrimpbrat.
struct FakeProcess {
    killed: bool,
    live: Arc<AtomicUsize>,
}

impl LaunchedProcess for FakeProcess {
    fn poll(&mut self) -> ProcessState {
        if self.killed {
            ProcessState::Exited { code: Some(0) }
        } else {
            ProcessState::Running
        }
    }
    fn kill(&mut self) {
        if !self.killed {
            self.killed = true;
            self.live.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl ProcessLauncher for FakeLauncher {
    fn spawn(
        &self,
        binary: Binary,
        args: &[String],
        _on_stderr: LineSink,
        _on_stdout: LineSink,
    ) -> Result<Box<dyn LaunchedProcess>, String> {
        assert_eq!(binary, Binary::Viewer);
        self.spawned.fetch_add(1, Ordering::Relaxed);
        self.live.fetch_add(1, Ordering::Relaxed);
        self.sdp_paths.lock().unwrap().push(
            args.iter()
                .zip(args.iter().skip(1))
                .filter(|(flag, _)| *flag == "--sdp")
                .map(|(_, path)| path.clone())
                .collect(),
        );
        Ok(Box::new(FakeProcess {
            killed: false,
            live: Arc::clone(&self.live),
        }))
    }
}

/// This machine: the page on one port, the NMOS node on another, wired
/// together exactly as `main` wires them — an IS-05 activation on the node
/// calls into the App, which is what opens a window.
struct Machine {
    page: String,
    node_port: u16,
    app: Arc<App>,
    directory: PathBuf,
    spawned: Arc<AtomicUsize>,
    live: Arc<AtomicUsize>,
    sdp_paths: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Machine {
    fn start(name: &str) -> Self {
        let directory = temp_dir(name);
        let spawned = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        let sdp_paths = Arc::new(Mutex::new(Vec::new()));
        let mut config = lunalux_config::Config::default();
        config.bench.results = directory.join("results");
        config.streams.directory = directory.join("streams");
        let node_port = free_port();
        config.node.port = node_port;

        let app = App::new_with_launcher(
            config,
            directory.join("config.toml"),
            Arc::new(FakeLauncher {
                spawned: Arc::clone(&spawned),
                live: Arc::clone(&live),
                sdp_paths: Arc::clone(&sdp_paths),
            }),
        );
        let page = serve_for_test(&app);
        lunalux_bench::node::serve(
            app.node(),
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), node_port),
            {
                let app = Arc::clone(&app);
                lunalux_bench::node::Actions::receivers(Arc::new(move |change| {
                    app.apply_receiver_change(change)
                }))
            },
        )
        .expect("the node must serve");
        Self {
            page,
            node_port,
            app,
            directory,
            spawned,
            live,
            sdp_paths,
        }
    }

    /// How many viewer processes this machine has running and has not
    /// killed — `/api/ps`'s question, asked of the fake launcher.
    fn live_viewers(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// A controller looking at this machine from outside — our own
    /// `lunalux-nmos` client, the one written against real hardware.
    fn controller(&self) -> NmosClient<TcpTransport> {
        NmosClient::with_timeout("127.0.0.1", self.node_port, Duration::from_secs(5))
    }

    /// Every destination this machine advertises, by the label a
    /// controller reads, paired with its resource id.
    fn advertised(&self) -> Vec<(String, String)> {
        self.controller()
            .receivers()
            .expect("this machine's receivers must list")
            .into_iter()
            .map(|receiver| (receiver.label, receiver.id))
            .collect()
    }

    /// The Settings panel's own round trip: read what it shows, change one
    /// field, send the whole form back — which is how the browser does it.
    fn save_slots(&self, slots: &str) -> Value {
        let settings = get(&self.page, "/api/settings").expect("the settings panel answers");
        let mut form = settings["settings"].clone();
        form["viewer"]["slots"] = Value::String(slots.to_string());
        post(&self.page, "/api/settings/save", &form.to_string()).expect("a save answers")
    }

    fn slots(&self) -> Vec<Value> {
        get(&self.page, "/api/slots").expect("the slot list answers")["slots"]
            .as_array()
            .expect("a list of slots")
            .clone()
    }

    fn slot(&self, name: &str) -> Value {
        self.slots()
            .into_iter()
            .find(|slot| slot["name"] == name)
            .unwrap_or_else(|| panic!("no slot called {name}"))
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.directory).ok();
    }
}

// -------------------------------------------------------------- acceptance

/// The brief's first acceptance criterion, in one test: reshape from two
/// slots to four in Settings; the node advertises four, a controller sees
/// the new names, and the UUIDs of the kept names have not moved.
#[test]
fn growing_two_slots_into_four_keeps_the_two_that_were_already_there() {
    let machine = Machine::start("reshape");

    // A machine nobody has configured is already routable: two
    // destinations, present with no window open anywhere (ADR 0018).
    let before = machine.advertised();
    assert_eq!(before.len(), 2, "{before:?}");
    assert!(
        before[0].0.ends_with(".viewer.Viewer 1"),
        "a slot's advertised name says whose machine and which slot: {:?}",
        before[0].0
    );

    let saved = machine.save_slots("Viewer 1, Viewer 2, MultiviewTopLeft, MultiviewTopRight");
    assert!(saved["error"].is_null(), "{saved}");

    // The reshape is live — nothing restarted, and the node did not have
    // to be rebuilt to advertise it.
    let after = machine.advertised();
    assert_eq!(after.len(), 4, "{after:?}");
    let names: Vec<&str> = after.iter().map(|(label, _)| label.as_str()).collect();
    assert!(
        names
            .iter()
            .any(|l| l.ends_with(".viewer.MultiviewTopLeft"))
            && names
                .iter()
                .any(|l| l.ends_with(".viewer.MultiviewTopRight")),
        "a controller cannot see the slots that were just added: {names:?}"
    );

    // …and the two the operator did not touch are the same resources they
    // were, so a controller's saved route to them still points at them.
    for (label, id) in &before {
        assert_eq!(
            after.iter().find(|(l, _)| l == label).map(|(_, id)| id),
            Some(id),
            "{label} changed identity when a *different* slot was added"
        );
    }

    // Shrinking is the same act in the other direction: a destination this
    // machine no longer offers stops being advertised, rather than
    // lingering as something a controller can route to and get nothing
    // from.
    assert!(machine.save_slots("Viewer 1")["error"].is_null());
    let smaller = machine.advertised();
    assert_eq!(smaller.len(), 1, "{smaller:?}");
    assert_eq!(smaller[0].1, before[0].1, "the survivor changed identity");

    // And a slot that comes back under its old name comes back as itself —
    // the identity file remembers slots nothing is currently offering.
    assert!(machine.save_slots("Viewer 1, Viewer 2")["error"].is_null());
    assert_eq!(
        machine.advertised(),
        before,
        "a slot came back as a stranger"
    );
}

/// Renaming is the other half of the same rule, and the reason it is not
/// merely an implementation detail: a slot's name *is* its identity, so a
/// rename is a new destination and a controller has to be told.
#[test]
fn a_renamed_slot_is_a_new_destination_and_the_old_one_is_gone() {
    let machine = Machine::start("rename");
    let before = machine.advertised();
    let (old_label, old_id) = before[1].clone();

    assert!(machine.save_slots("Viewer 1, Confidence")["error"].is_null());

    let after = machine.advertised();
    assert_eq!(after.len(), 2);
    assert!(
        !after.iter().any(|(label, _)| *label == old_label),
        "the slot kept its old name after being renamed: {after:?}"
    );
    let confidence = after
        .iter()
        .find(|(label, _)| label.ends_with(".viewer.Confidence"))
        .expect("the new name is advertised");
    assert_ne!(
        confidence.1, old_id,
        "a renamed slot must be a different resource — a controller's saved \
         route to the old one is not a route to this"
    );
}

/// The brief's second acceptance criterion: one slot fed by hand and one
/// routed here by a controller, at the same time, both visible and both
/// named — *"one slot, two doors, same window tile"*.
#[test]
fn one_slot_fed_by_hand_and_one_routed_here_are_both_shown_by_name() {
    let machine = Machine::start("two-doors");
    assert!(machine.save_slots("Program, Confidence")["error"].is_null());

    // Door one: a stream the operator already has in hand. No device is
    // consulted at any point — this is the receiving half of a two-machine
    // test, which has no box in the chain at all (TR-04).
    let shown = post(
        &machine.page,
        "/api/slots/show",
        &serde_json::json!({ "slot": "Confidence", "sdp": OTHER_SDP }).to_string(),
    )
    .expect("the manual door answers");
    assert!(shown["error"].is_null(), "{shown}");

    // Door two: a controller elsewhere routes something to the other slot.
    let controller = machine.controller();
    let program = controller
        .receivers()
        .unwrap()
        .into_iter()
        .find(|r| r.label.ends_with(".viewer.Program"))
        .expect("Program is one of this machine's destinations");
    controller
        .patch_receiver(&program, StreamSource::Sdp(SDP), true)
        .expect("a controller must be able to route to a declared slot");

    // Both doors led to the same place: two filled slots, each saying
    // which door it was. A watch starts on its own thread, so this waits
    // for the window rather than assuming the button press was the whole
    // of it.
    let (confidence, program_slot) = wait_until(Duration::from_secs(10), || {
        let confidence = machine.slot("Confidence");
        let program_slot = machine.slot("Program");
        (confidence["phase"] == "live" && program_slot["phase"] == "live")
            .then_some((confidence, program_slot))
    })
    .expect("both slots should have ended up showing something");
    assert_eq!(confidence["source"], "manual", "{confidence}");
    assert_eq!(program_slot["source"], "nmos", "{program_slot}");
    assert_eq!(confidence["live"], true, "{confidence}");
    assert_eq!(program_slot["live"], true, "{program_slot}");

    // Named on the card, and named the same way on the Watch list — the
    // window's tiles are the slots, so one name serves all three views.
    let watched: Vec<String> = get(&machine.page, "/api/watch").expect("the watch list answers")
        ["channels"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["finished"] == false)
        .map(|row| row["channel"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        watched.contains(&"Program".to_string()) && watched.contains(&"Confidence".to_string()),
        "the Watch list does not name both slots: {watched:?}"
    );

    // One window, however many slots (M4-14, unchanged by this brief):
    // both streams went to the *same* process as two `--sdp` flags, not to
    // one process per slot — on Darwin a second viewer process means a
    // second capture tap, and taps are charged per interface rather than
    // per flow.
    assert!(
        machine.spawned.load(Ordering::Relaxed) >= 1,
        "no viewer ran"
    );
    let last = machine
        .sdp_paths
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a viewer was launched");
    assert_eq!(
        last.len(),
        2,
        "two filled slots must be two tiles in one window, not two windows: {last:?}"
    );

    // Emptying one leaves the other showing, and the emptied slot is still
    // a destination — ADR 0018's "closing the window sets the receiver
    // inactive rather than deleting it".
    let cleared = post(
        &machine.page,
        "/api/slots/clear",
        &serde_json::json!({ "slot": "Program" }).to_string(),
    )
    .expect("clearing answers");
    assert!(cleared["error"].is_null(), "{cleared}");
    assert_eq!(machine.slot("Program")["source"], "empty");
    assert_eq!(machine.slot("Confidence")["source"], "manual");
    assert!(
        !controller.receiver_active(&program).unwrap().enabled,
        "a controller must be told this machine stopped showing its stream"
    );
    assert_eq!(
        machine.advertised().len(),
        2,
        "an emptied slot is still somewhere a controller can route to"
    );
}

/// A slot deleted while it is showing something takes its window with it.
///
/// The window belongs to the destination, not the other way round (ADR
/// 0018) — so a tile left open for a destination this machine no longer
/// offers would be a window with nothing on the page able to close it.
#[test]
fn deleting_a_slot_that_is_showing_something_closes_it() {
    let machine = Machine::start("delete-live");
    assert!(machine.save_slots("Program, Confidence")["error"].is_null());
    assert!(post(
        &machine.page,
        "/api/slots/show",
        &serde_json::json!({ "slot": "Confidence", "sdp": SDP }).to_string(),
    )
    .expect("the manual door answers")["error"]
        .is_null());
    wait_until(Duration::from_secs(10), || {
        (machine.slot("Confidence")["phase"] == "live").then_some(())
    })
    .expect("the slot should be showing something before it is deleted");

    assert!(machine.save_slots("Program")["error"].is_null());

    // Gone from the network…
    let advertised = machine.advertised();
    assert_eq!(advertised.len(), 1, "{advertised:?}");
    // …and gone from this machine's screen, rather than left running with
    // nothing able to stop it.
    let watching: Vec<String> = get(&machine.page, "/api/watch").expect("the watch list answers")
        ["channels"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["finished"] == false)
        .map(|row| row["channel"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        !watching.contains(&"Confidence".to_string()),
        "a deleted slot left its window open: {watching:?}"
    );
}

/// V-05's acceptance at the machine level: **one source, several
/// destinations**.
///
/// The owner patched one source to a second window and it said "no
/// signal". Fan-out is not an edge case — it is the reason ST 2110 uses
/// multicast at all, and it is the multiviewer's core operation. So: the
/// same stream into three slots, through both doors (pasted by hand and
/// routed by a controller), all three filled at once; emptying one leaves
/// the others showing; and filling it again works.
#[test]
fn one_source_patched_to_three_slots_fills_all_three() {
    let machine = Machine::start("one-source-many-slots");
    assert!(machine.save_slots("Program, Confidence, Preview")["error"].is_null());

    // Two slots fed by hand from the *same* description — the manual path,
    // first-class as always (R-03).
    for slot in ["Confidence", "Preview"] {
        let shown = post(
            &machine.page,
            "/api/slots/show",
            &serde_json::json!({ "slot": slot, "sdp": SDP }).to_string(),
        )
        .expect("the manual door answers");
        assert!(shown["error"].is_null(), "{slot}: {shown}");
    }

    // And the third from a controller, routing that same source here.
    let controller = machine.controller();
    let program = controller
        .receivers()
        .unwrap()
        .into_iter()
        .find(|r| r.label.ends_with(".viewer.Program"))
        .expect("Program is one of this machine's destinations");
    controller
        .patch_receiver(&program, StreamSource::Sdp(SDP), true)
        .expect("a controller must be able to route to a declared slot");

    let live = |machine: &Machine| {
        ["Program", "Confidence", "Preview"]
            .iter()
            .all(|name| machine.slot(name)["phase"] == "live")
    };
    wait_until(Duration::from_secs(10), || live(&machine).then_some(()))
        .expect("one source patched to three slots must fill all three");

    // One window, three tiles, one arriving flow: the viewer is asked for
    // all three streams in one process, and `Engine::add_receivers` binds
    // *one* socket for them and gives each slot its own consumer of that
    // flow. Three processes — or three sockets — would be three taps and
    // three copies of a stream that arrives once.
    let last = machine
        .sdp_paths
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a viewer was launched");
    assert_eq!(
        last.len(),
        3,
        "three slots on one source must be three tiles in one window: {last:?}"
    );

    // Unpatching one leaves the others playing.
    let cleared = post(
        &machine.page,
        "/api/slots/clear",
        &serde_json::json!({ "slot": "Preview" }).to_string(),
    )
    .expect("clearing answers");
    assert!(cleared["error"].is_null(), "{cleared}");
    assert_eq!(machine.slot("Preview")["source"], "empty");
    wait_until(Duration::from_secs(10), || {
        (machine.slot("Program")["phase"] == "live"
            && machine.slot("Confidence")["phase"] == "live")
            .then_some(())
    })
    .expect("emptying one slot stopped the two still routed from the same source");

    // And re-patching it works — the same source, back into the slot it
    // just left.
    let again = post(
        &machine.page,
        "/api/slots/show",
        &serde_json::json!({ "slot": "Preview", "sdp": SDP }).to_string(),
    )
    .expect("the manual door answers");
    assert!(again["error"].is_null(), "{again}");
    wait_until(Duration::from_secs(10), || live(&machine).then_some(()))
        .expect("re-patching a source into a slot it had left must work");
}

/// R-35's acceptance, and the regression the owner watched live on
/// shrimpbrat on 2026-09-02: **a re-patched viewer must not leave the old
/// one running.**
///
/// Re-patching a slot opened a new viewer without reaping the old one.
/// The old process's parent died and launchd adopted it, so nothing in
/// the UI named it — the slot showed the new viewer — while it stayed
/// joined to the same three multicast groups at 79% of a core, receiving
/// every stream twice through one adapter. The sender's own stats measured
/// what that cost: 2,165,532 late packets over the run, and the instant
/// the ghost was killed, `late` froze at that number while 2.1M more
/// packets went out with none.
///
/// So: patch a slot, re-patch it to a different source, re-patch it back,
/// and count. Exactly one viewer process may survive each step, and it
/// must be the current one.
#[test]
fn re_patching_a_slot_does_not_leave_the_old_viewer_running() {
    let machine = Machine::start("repatch-reaps-the-old-viewer");
    assert!(machine.save_slots("Program")["error"].is_null());

    let show = |sdp: &str| {
        let answer = post(
            &machine.page,
            "/api/slots/show",
            &serde_json::json!({ "slot": "Program", "sdp": sdp }).to_string(),
        )
        .expect("the manual door answers");
        assert!(answer["error"].is_null(), "{answer}");
        wait_until(Duration::from_secs(10), || {
            (machine.slot("Program")["phase"] == "live").then_some(())
        })
        .expect("the slot should end up showing what it was given");
    };

    show(SDP);
    assert_eq!(
        machine.live_viewers(),
        1,
        "the first patch opened no window"
    );

    // The re-patch: the same slot, a different source. This is the exact
    // act that orphaned pid 43599.
    show(OTHER_SDP);
    assert_eq!(
        machine.live_viewers(),
        1,
        "re-patching left the old viewer running — it is still joined to \
         the old groups, and nothing in the UI names it"
    );

    // And again, back to where it started: an orphan per re-patch would
    // show up here as two.
    show(SDP);
    assert_eq!(
        machine.live_viewers(),
        1,
        "each re-patch leaves another viewer behind"
    );

    // It really did restart rather than quietly reusing one window, which
    // is the other way this assertion could pass for the wrong reason.
    assert!(
        machine.spawned.load(Ordering::Relaxed) >= 3,
        "the slot never actually re-pointed: {} spawns",
        machine.spawned.load(Ordering::Relaxed)
    );

    // Emptying the slot takes the last one with it: no process outlives
    // the slot that owned it.
    let cleared = post(
        &machine.page,
        "/api/slots/clear",
        &serde_json::json!({ "slot": "Program" }).to_string(),
    )
    .expect("clearing answers");
    assert!(cleared["error"].is_null(), "{cleared}");
    assert_eq!(
        machine.live_viewers(),
        0,
        "clearing a slot left its viewer running"
    );
}

/// The same rule where it is hardest and where V-05 must not be
/// regressed: three slots sharing **one** viewer process (M4-14 fan-out),
/// and one of them re-patched.
///
/// The set is rebuilt, so the process is genuinely replaced — but there is
/// still exactly one of it, showing three streams, and no ghost of the
/// previous set left behind holding three multicast memberships open.
#[test]
fn re_patching_one_of_three_fanned_out_slots_still_leaves_one_viewer() {
    let machine = Machine::start("repatch-during-fan-out");
    assert!(machine.save_slots("Program, Confidence, Preview")["error"].is_null());

    let show = |slot: &str, sdp: &str| {
        let answer = post(
            &machine.page,
            "/api/slots/show",
            &serde_json::json!({ "slot": slot, "sdp": sdp }).to_string(),
        )
        .expect("the manual door answers");
        assert!(answer["error"].is_null(), "{slot}: {answer}");
    };

    for slot in ["Program", "Confidence", "Preview"] {
        show(slot, SDP);
    }
    wait_until(Duration::from_secs(10), || {
        ["Program", "Confidence", "Preview"]
            .iter()
            .all(|name| machine.slot(name)["phase"] == "live")
            .then_some(())
    })
    .expect("three slots on one source must all fill");
    assert_eq!(machine.live_viewers(), 1, "fan-out is one process (M4-14)");

    // Re-point the middle one somewhere else. The other two keep playing,
    // in the same single window, and the window they were in goes.
    show("Confidence", OTHER_SDP);
    wait_until(Duration::from_secs(10), || {
        ["Program", "Confidence", "Preview"]
            .iter()
            .all(|name| machine.slot(name)["phase"] == "live")
            .then_some(())
    })
    .expect("re-patching one slot must not stop the other two");
    assert_eq!(
        machine.live_viewers(),
        1,
        "a re-patch during fan-out left the previous three-stream viewer \
         running — the machine is now receiving everything twice"
    );

    // Still one window with three tiles: this is the V-05 property, and
    // R-35 must not have traded it for the reaping.
    let last = machine
        .sdp_paths
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a viewer was launched");
    assert_eq!(
        last.len(),
        3,
        "three filled slots must still be three tiles in one window: {last:?}"
    );
}

/// Slots are configured, not conjured: nothing opens a window for a
/// destination this machine does not advertise, whichever door it comes
/// through.
#[test]
fn a_slot_nobody_declared_is_refused_rather_than_invented() {
    let machine = Machine::start("undeclared");
    let refused = post(
        &machine.page,
        "/api/slots/show",
        &serde_json::json!({ "slot": "MultiviewTopLeft", "sdp": SDP }).to_string(),
    )
    .expect("an answer");
    let message = refused["error"].as_str().expect("a sentence, not a panic");
    assert!(message.contains("MultiviewTopLeft"), "{message}");
    assert!(message.contains("Settings"), "{message}");
    assert_eq!(machine.spawned.load(Ordering::Relaxed), 0);
}

/// A slot list the panel would accept and the file would refuse is a
/// machine that cannot reopen its own settings, so both doors use the one
/// parser — and a refusal names what was wrong with what was typed.
#[test]
fn a_slot_list_that_could_not_be_saved_is_refused_in_words() {
    let machine = Machine::start("refusals");
    for (typed, needle) in [
        ("Left, Left", "more than one slot"),
        ("Left,,Right", "has no name"),
    ] {
        let answer = machine.save_slots(typed);
        let message = answer["error"]
            .as_str()
            .unwrap_or_else(|| panic!("{typed:?} was accepted: {answer}"));
        assert!(message.contains(needle), "{typed:?} said {message:?}");
    }
    // Nothing was written down, so the machine still offers what it did.
    assert_eq!(machine.advertised().len(), 2);
    assert_eq!(
        machine.app.config().viewer_slots(),
        ["Viewer 1", "Viewer 2"]
    );
}

// ------------------------------------------------------------------ plumbing

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lunalux-bench-viewer-slots-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A port nothing is using. The node has to be *built* with the port it
/// serves on — the port ends up in every URL it publishes — so binding
/// zero and reading it back afterwards is not open to us.
fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

fn request(base: &str, path: &str, body: Option<&str>) -> Option<String> {
    let addr = base.trim_start_matches("http://");
    let mut stream = TcpStream::connect(addr).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let request = match body {
        Some(body) => format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        None => format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    };
    stream.write_all(request.as_bytes()).ok()?;
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).ok()?;
    let text = String::from_utf8_lossy(&answer);
    let (_, body) = text.split_once("\r\n\r\n")?;
    Some(body.to_string())
}

fn get(base: &str, path: &str) -> Option<Value> {
    serde_json::from_str(&request(base, path, None)?).ok()
}

fn post(base: &str, path: &str, body: &str) -> Option<Value> {
    serde_json::from_str(&request(base, path, Some(body))?).ok()
}
