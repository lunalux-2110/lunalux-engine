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
    /// The slot each spawn was a window for (`--slot`), in order — one
    /// window per slot since V-05.
    opened: Arc<Mutex<Vec<String>>>,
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
        self.opened.lock().unwrap().push(
            args.iter()
                .zip(args.iter().skip(1))
                .find(|(flag, _)| *flag == "--slot")
                .map(|(_, slot)| slot.clone())
                .unwrap_or_default(),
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
    opened: Arc<Mutex<Vec<String>>>,
}

impl Machine {
    fn start(name: &str) -> Self {
        let directory = temp_dir(name);
        let spawned = Arc::new(AtomicUsize::new(0));
        let live = Arc::new(AtomicUsize::new(0));
        let opened = Arc::new(Mutex::new(Vec::new()));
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
                opened: Arc::clone(&opened),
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
            opened,
        }
    }

    /// The slots windows were opened for, sorted.
    fn opened(&self) -> Vec<String> {
        let mut opened = self.opened.lock().unwrap().clone();
        opened.sort();
        opened
    }

    /// Asks what `slot` should show, the way its window does (V-05) — as
    /// process `pid`.
    fn ask(&self, slot: &str, pid: u32) -> Value {
        post(
            &self.page,
            "/api/viewers/ask",
            &serde_json::json!({ "name": slot, "pid": pid }).to_string(),
        )
        .expect("the window's question answers")
    }

    /// The description `slot`'s window is told to show, or `None` for NO
    /// SIGNAL.
    fn window_shows(&self, slot: &str, pid: u32) -> Option<String> {
        let asked = self.ask(slot, pid);
        assert_eq!(asked["yours"], true, "{slot}: {asked}");
        asked["feed"]["sdp"].as_str().map(str::to_string)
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
/// named — *"one slot, two doors"* — and since V-05, each in a window of
/// its own.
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
    // which door it was, each with its window open.
    let (confidence, program_slot) = wait_until(Duration::from_secs(10), || {
        let confidence = machine.slot("Confidence");
        let program_slot = machine.slot("Program");
        (confidence["window"] == true && program_slot["window"] == true)
            .then_some((confidence, program_slot))
    })
    .expect("both slots should have ended up with a window");
    assert_eq!(confidence["source"], "manual", "{confidence}");
    assert_eq!(program_slot["source"], "nmos", "{program_slot}");

    // **One window per slot** (V-05): separately draggable, separately
    // named — two slots are two windows, each told its own picture.
    assert_eq!(machine.opened(), ["Confidence", "Program"]);
    assert_eq!(
        machine.window_shows("Confidence", 101),
        Some(OTHER_SDP.to_string())
    );
    assert_eq!(machine.window_shows("Program", 102), Some(SDP.to_string()));

    // Emptying one leaves the other showing, the emptied slot is still a
    // destination (ADR 0018), and **its window stays** on NO SIGNAL: only
    // the operator closes a window.
    let cleared = post(
        &machine.page,
        "/api/slots/clear",
        &serde_json::json!({ "slot": "Program" }).to_string(),
    )
    .expect("clearing answers");
    assert!(cleared["error"].is_null(), "{cleared}");
    assert_eq!(machine.slot("Program")["source"], "empty");
    assert_eq!(machine.slot("Program")["window"], true);
    assert_eq!(machine.window_shows("Program", 102), None);
    assert_eq!(machine.slot("Confidence")["source"], "manual");
    assert_eq!(
        machine.live_viewers(),
        2,
        "emptying a slot closed its window"
    );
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

/// A slot deleted in Settings takes the window this machine opened for it
/// with it, and a window the operator opened is told the slot is gone.
///
/// The window belongs to the destination, not the other way round (ADR
/// 0018), and deleting a node is done in Settings (ADR 0033 §2) — so a
/// window left running for a destination this machine no longer offers
/// would be a process nothing on the page could stop.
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
    assert_eq!(
        machine.live_viewers(),
        1,
        "showing a stream opened a window"
    );

    assert!(machine.save_slots("Program")["error"].is_null());

    // Gone from the network…
    let advertised = machine.advertised();
    assert_eq!(advertised.len(), 1, "{advertised:?}");
    // …and from this machine's screen, rather than left running with
    // nothing able to stop it.
    assert_eq!(
        machine.live_viewers(),
        0,
        "a deleted slot left its window open"
    );
    // A window asking after it is told, in words.
    let asked = machine.ask("Confidence", 101);
    assert_eq!(asked["gone"], true, "{asked}");
}

/// **One source, several destinations** — the fan-out the multiviewer is
/// built on, and V-05's (the earlier V-05, *"a second window said no
/// signal"*) before this one.
///
/// The same stream into three slots, through both doors (pasted by hand and
/// routed by a controller): three windows, each showing it; emptying one
/// leaves that window on NO SIGNAL and the others showing; filling it again
/// puts the picture back in the window it already has.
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

    wait_until(Duration::from_secs(10), || {
        ["Program", "Confidence", "Preview"]
            .iter()
            .all(|name| machine.slot(name)["window"] == true)
            .then_some(())
    })
    .expect("one source patched to three slots must open all three");
    for (pid, name) in [(101, "Program"), (102, "Confidence"), (103, "Preview")] {
        assert_eq!(
            machine.window_shows(name, pid),
            Some(SDP.to_string()),
            "{name}"
        );
    }
    assert_eq!(machine.live_viewers(), 3, "one window per slot (V-05)");

    // Unpatching one leaves the others playing, and its own window open.
    let cleared = post(
        &machine.page,
        "/api/slots/clear",
        &serde_json::json!({ "slot": "Preview" }).to_string(),
    )
    .expect("clearing answers");
    assert!(cleared["error"].is_null(), "{cleared}");
    assert_eq!(machine.slot("Preview")["source"], "empty");
    assert_eq!(machine.window_shows("Preview", 103), None);
    assert_eq!(machine.window_shows("Program", 101), Some(SDP.to_string()));
    assert_eq!(
        machine.window_shows("Confidence", 102),
        Some(SDP.to_string())
    );
    assert_eq!(machine.live_viewers(), 3);

    // And re-patching it works — the same source, back into the window it
    // never left.
    let again = post(
        &machine.page,
        "/api/slots/show",
        &serde_json::json!({ "slot": "Preview", "sdp": SDP }).to_string(),
    )
    .expect("the manual door answers");
    assert!(again["error"].is_null(), "{again}");
    assert_eq!(machine.window_shows("Preview", 103), Some(SDP.to_string()));
    assert_eq!(
        machine.spawned.load(Ordering::Relaxed),
        3,
        "a slot whose window is open gets its picture changed, not a second window"
    );
}

/// R-35's acceptance, and the regression the owner watched live on
/// shrimpbrat on 2026-09-02: **a re-patched viewer must not leave the old
/// one running.**
///
/// Re-patching a slot opened a new viewer without reaping the old one.
/// The old process's parent died and launchd adopted it, so nothing in
/// the UI named it — the slot showed the new viewer — while it stayed
/// joined to the same three multicast groups at 79% of a core, receiving
/// every stream twice through one adapter.
///
/// Since V-05 a re-patch starts no process at all: the window the slot
/// already has is told its new picture. So: patch, re-patch to a different
/// source, re-patch back — one window throughout, showing the current one.
#[test]
fn re_patching_a_slot_changes_the_picture_in_the_window_it_has() {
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
        assert_eq!(machine.window_shows("Program", 101), Some(sdp.to_string()));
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
    show(SDP);
    assert_eq!(
        machine.live_viewers(),
        1,
        "re-patching left another viewer running"
    );
    assert_eq!(
        machine.spawned.load(Ordering::Relaxed),
        1,
        "re-patching opened a window when the slot already had one"
    );

    // Emptying the slot is NO SIGNAL in the same window, not a window
    // closing (V-05).
    let cleared = post(
        &machine.page,
        "/api/slots/clear",
        &serde_json::json!({ "slot": "Program" }).to_string(),
    )
    .expect("clearing answers");
    assert!(cleared["error"].is_null(), "{cleared}");
    assert_eq!(machine.window_shows("Program", 101), None);
    assert_eq!(
        machine.live_viewers(),
        1,
        "clearing a slot closed its window"
    );
}

/// The same rule during fan-out: three slots on one source, one of them
/// re-patched. Three windows before, three after, and only the re-patched
/// one's picture changed.
#[test]
fn re_patching_one_of_three_fanned_out_slots_changes_only_that_window() {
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
    assert_eq!(machine.live_viewers(), 3, "one window per slot (V-05)");

    show("Confidence", OTHER_SDP);
    assert_eq!(
        machine.window_shows("Confidence", 102),
        Some(OTHER_SDP.to_string())
    );
    assert_eq!(machine.window_shows("Program", 101), Some(SDP.to_string()));
    assert_eq!(machine.window_shows("Preview", 103), Some(SDP.to_string()));
    assert_eq!(machine.live_viewers(), 3);
    assert_eq!(machine.spawned.load(Ordering::Relaxed), 3);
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

// ------------------------------------------------ V-05: a TV on the desk

impl Machine {
    /// What opening LunaLux Viewer from its icon does first: ask for a slot
    /// to be — as process `pid`.
    fn open_viewer(&self, pid: u32) -> Value {
        post(
            &self.page,
            "/api/viewers/open",
            &serde_json::json!({ "pid": pid }).to_string(),
        )
        .expect("opening a viewer answers")
    }

    fn receiver(&self, slot: &str) -> lunalux_nmos::Receiver {
        self.controller()
            .receivers()
            .unwrap()
            .into_iter()
            .find(|r| r.label.ends_with(&format!(".viewer.{slot}")))
            .unwrap_or_else(|| panic!("{slot} is not advertised"))
    }
}

/// The owner's first step, as a test: open Viewer with nothing routed and
/// get a named window that is already a destination on the network; open
/// another and get the next name; and once every slot has a window, the
/// next one is a new slot — written to the settings and advertised.
#[test]
fn opening_viewer_with_nothing_routed_is_a_named_window_on_the_network() {
    let machine = Machine::start("open-viewer");

    let first = machine.open_viewer(1);
    assert_eq!(first["name"], "Viewer 1", "{first}");
    assert_eq!(first["yours"], true, "{first}");
    assert!(
        first["feed"].is_null(),
        "nothing is routed, so NO SIGNAL: {first}"
    );
    assert!(
        first["label"]
            .as_str()
            .unwrap()
            .ends_with(".viewer.Viewer 1"),
        "{first}"
    );
    machine.receiver("Viewer 1");

    assert_eq!(machine.open_viewer(2)["name"], "Viewer 2");
    let third = machine.open_viewer(3);
    assert_eq!(third["name"], "Viewer 3", "{third}");
    assert_eq!(
        machine.app.config().viewer_slots(),
        ["Viewer 1", "Viewer 2", "Viewer 3"]
    );
    let saved = std::fs::read_to_string(machine.directory.join("config.toml")).unwrap();
    assert!(
        saved.contains("Viewer 3"),
        "the new slot was not saved: {saved}"
    );
    machine.receiver("Viewer 3");
    assert_eq!(machine.advertised().len(), 3);

    // Every one of them the page lists with its window open, and none of
    // them is a process this machine started: the operator opened them.
    assert!(machine.slots().iter().all(|slot| slot["window"] == true));
    assert_eq!(machine.spawned.load(Ordering::Relaxed), 0);
}

/// Patch to it → picture; unpatch → NO SIGNAL, and the window stays.
#[test]
fn a_route_changes_an_open_windows_picture_and_an_unroute_leaves_it_open() {
    let machine = Machine::start("route-an-open-window");
    assert_eq!(machine.open_viewer(1)["name"], "Viewer 1");
    let controller = machine.controller();
    let receiver = machine.receiver("Viewer 1");

    controller
        .patch_receiver(&receiver, StreamSource::Sdp(SDP), true)
        .expect("a controller routes to an open window");
    assert_eq!(machine.window_shows("Viewer 1", 1), Some(SDP.to_string()));
    assert_eq!(
        machine.spawned.load(Ordering::Relaxed),
        0,
        "a route to a slot whose window is open opened a second window"
    );

    controller
        .disconnect_receiver(&receiver)
        .expect("a controller unroutes");
    assert_eq!(machine.window_shows("Viewer 1", 1), None, "NO SIGNAL");
    assert_eq!(machine.slot("Viewer 1")["window"], true, "the window stays");
    assert_eq!(machine.slot("Viewer 1")["source"], "empty");
    assert_eq!(machine.spawned.load(Ordering::Relaxed), 0);
    assert_eq!(machine.advertised().len(), 2);
}

/// Closing is the operator's act, and it is the only thing that takes a
/// slot's window away: the receiver goes inactive, the destination stays.
#[test]
fn closing_a_window_stops_its_receiver_and_keeps_the_destination() {
    let machine = Machine::start("close-a-window");
    assert_eq!(machine.open_viewer(1)["name"], "Viewer 1");
    let controller = machine.controller();
    let receiver = machine.receiver("Viewer 1");
    controller
        .patch_receiver(&receiver, StreamSource::Sdp(SDP), true)
        .unwrap();
    assert_eq!(machine.window_shows("Viewer 1", 1), Some(SDP.to_string()));

    let released = post(
        &machine.page,
        "/api/viewers/release",
        &serde_json::json!({ "name": "Viewer 1", "pid": 1 }).to_string(),
    )
    .unwrap();
    assert_eq!(released["released"], true, "{released}");
    machine.app.reconcile_receivers();

    assert!(!controller.receiver_active(&receiver).unwrap().enabled);
    let slot = machine.slot("Viewer 1");
    assert_eq!(slot["window"], false, "{slot}");
    assert!(
        slot["note"].as_str().unwrap_or_default().contains("closed"),
        "the page says why nothing is received: {slot}"
    );
    assert_eq!(machine.advertised().len(), 2, "the destination stays");
    // Nothing reopens it: the operator closed it.
    machine.app.reconcile_receivers();
    assert_eq!(machine.spawned.load(Ordering::Relaxed), 0);
}

/// One window, one slot: a second window cannot be a slot that is open.
#[test]
fn a_second_window_cannot_take_a_slot_that_is_open() {
    let machine = Machine::start("one-window-a-slot");
    assert_eq!(machine.open_viewer(1)["name"], "Viewer 1");
    let second = machine.ask("Viewer 1", 2);
    assert_eq!(second["yours"], false, "{second}");
    assert_eq!(second["held_by"], 1, "{second}");
}

/// The name is editable from the window, lands in Settings in the slot's
/// place, and is what the network calls the receiver from then on.
#[test]
fn a_window_renames_itself() {
    let machine = Machine::start("rename-a-window");
    assert_eq!(machine.open_viewer(1)["name"], "Viewer 1");
    let rename = |to: &str| {
        post(
            &machine.page,
            "/api/viewers/rename",
            &serde_json::json!({ "name": "Viewer 1", "to": to, "pid": 1 }).to_string(),
        )
        .unwrap()
    };

    // Refused in words, with nothing moved: a name another slot has, and
    // a name the settings file would read back as two.
    assert!(rename("Viewer 2")["error"]
        .as_str()
        .unwrap()
        .contains("already"));
    assert!(rename("Left, Right")["error"]
        .as_str()
        .unwrap()
        .contains("comma"));
    assert_eq!(
        machine.app.config().viewer_slots(),
        ["Viewer 1", "Viewer 2"]
    );

    let renamed = rename("Program");
    assert_eq!(renamed["name"], "Program", "{renamed}");
    assert_eq!(
        renamed["yours"], true,
        "the window keeps its slot: {renamed}"
    );
    assert_eq!(machine.app.config().viewer_slots(), ["Program", "Viewer 2"]);
    let labels: Vec<String> = machine.advertised().into_iter().map(|(l, _)| l).collect();
    assert!(
        labels.iter().any(|l| l.ends_with(".viewer.Program")),
        "{labels:?}"
    );
    assert!(
        !labels.iter().any(|l| l.ends_with(".viewer.Viewer 1")),
        "{labels:?}"
    );
    assert_eq!(machine.slot("Program")["window"], true);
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

/// N-13: a window says what its stream has delivered every time it asks,
/// and the slot's receiver reports it through the node service — frames
/// arriving, then, once they stop, **no signal** two seconds after the
/// last one, from the window's own counters and nobody else's. Closing the
/// window takes the report away.
#[test]
fn a_windows_counters_become_its_slots_report_of_what_it_gets() {
    let machine = Machine::start("window-reports");
    assert_eq!(machine.open_viewer(1)["name"], "Viewer 1");
    let key = "viewer:Viewer 1";
    let ask = |frames: u64| {
        post(
            &machine.page,
            "/api/viewers/ask",
            &serde_json::json!({
                "name": "Viewer 1", "pid": 1,
                "counters": {
                    "payload_bytes": frames * 4_000_000, "packets": frames * 4_000,
                    "frames": frames, "packets_lost": 0, "frames_damaged": 0,
                },
            })
            .to_string(),
        )
        .expect("the window's question answers")
    };

    // Half-second asks, as the window makes them, with frames arriving.
    let mut frames = 0;
    for _ in 0..4 {
        frames += 30;
        ask(frames);
        std::thread::sleep(Duration::from_millis(500));
    }
    ask(frames + 30);
    let report = machine
        .app
        .node_service()
        .receiver_report(key)
        .expect("the slot reports");
    assert_eq!(report.signal(), Some(true), "{report:?}");
    assert!(report.frames_per_s > 30.0, "{report:?}");

    // The sender dies: the window keeps asking and its counters stand
    // still.
    let stopped = std::time::Instant::now();
    wait_until(Duration::from_secs(5), || {
        ask(frames + 30);
        std::thread::sleep(Duration::from_millis(100));
        machine
            .app
            .node_service()
            .receiver_report(key)
            .filter(|report| report.signal() == Some(false))
    })
    .expect("the slot's own report never said no signal");
    assert!(
        stopped.elapsed() <= Duration::from_millis(2_700),
        "no signal took {:?}",
        stopped.elapsed()
    );

    // A window receiving nothing at all says `null`, and that is no signal
    // too.
    post(
        &machine.page,
        "/api/viewers/ask",
        &serde_json::json!({ "name": "Viewer 1", "pid": 1, "counters": null }).to_string(),
    )
    .unwrap();
    let report = machine.app.node_service().receiver_report(key).unwrap();
    assert!(!report.is_listening());

    // Closed: what it said goes with it.
    post(
        &machine.page,
        "/api/viewers/release",
        &serde_json::json!({ "name": "Viewer 1", "pid": 1 }).to_string(),
    )
    .unwrap();
    machine.app.reconcile_receivers();
    assert!(machine.app.node_service().receiver_report(key).is_none());
}
