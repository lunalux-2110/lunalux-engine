//! A viewer window that is one of this machine's viewer slots (V-05).
//!
//! Opening LunaLux Viewer from its icon used to look for a source, find
//! none, say so and close. The owner, on the bench day of 2026-09-26: *"it
//! opened up, said it had no source patched and then vanished."* A viewer
//! window is a TV on the operator's desk instead:
//!
//! - **It opens blank**, titled with its name, showing NO SIGNAL, and is
//!   already a receiver on this machine's node — because it *is* one of
//!   the machine's viewer slots. Bench (the engine) gives it the first slot
//!   with no window, or a new `Viewer N` (`lunalux-bench`'s `viewers.rs`).
//! - **It follows its slot.** Every half second it asks the engine what
//!   the slot should show, and patches its own picture when the answer
//!   changes. A route is a picture; an unroute is NO SIGNAL; neither
//!   closes the window.
//! - **Only the operator closes it.** Closing tells the engine, which
//!   takes the slot's receiver off the air and leaves it on the node.
//!
//! The same window is what a route to a slot with no window opens: the
//! engine starts `viewer-dev --slot <name>`, and from then on there is no
//! difference between a window the operator opened and one a controller
//! did.
//!
//! When the engine is not running the window still opens, says so, and
//! keeps asking — it joins the engine when it comes up, and a window
//! showing a picture keeps showing it through an engine restart.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use lunalux_view::app::{self, Patcher};
use lunalux_view::layout::{Composition, Layout};
use lunalux_view::source::{self, RunningSource, RunningSources, SdpInput, SourceSpec};

/// How often the window asks the engine what to show. The engine's side of
/// the same number is `lunalux_bench::viewers::ASK_EVERY`; a window that
/// stops asking for three seconds is taken to have closed.
const ASK_EVERY: Duration = Duration::from_millis(500);

/// How long one question may take. Loopback, a small JSON body, and an
/// engine that answers from memory: a second is already a sick engine.
const PATIENCE: Duration = Duration::from_secs(1);

/// What the window says while the engine cannot be reached.
const NO_ENGINE: [&str; 2] = [
    "LunaLux is not running, so nothing can be routed here.",
    "This window joins it when it starts.",
];

/// Which window this is to be.
pub enum Which {
    /// The window of this slot (`--slot`).
    Slot(String),
    /// Whichever slot the engine gives a window opened from the app icon.
    Next,
}

/// Everything the window needs that is not the slot itself.
pub struct Options {
    /// The engine's loopback port (its page's).
    pub port: u16,
    pub iface: Option<String>,
    pub codec_dir: Option<PathBuf>,
    pub fullscreen: bool,
}

/// Opens the window and follows its slot until the operator closes it.
pub fn run(which: Which, options: Options) -> Result<(), String> {
    let engine = Engine { port: options.port };
    let pid = std::process::id();

    // Asked before the window opens, so a window started for a slot that
    // already has one — a route arriving as a window from a previous run
    // claims its slot again — leaves without ever appearing.
    let first = match &which {
        Which::Slot(name) => engine.ask(name, pid, None, Value::Null),
        Which::Next => engine.open(pid),
    };
    // A window named on the command line that cannot be that slot says so
    // and goes; a window opened from the icon always opens, and keeps
    // asking until the engine gives it a slot.
    let known = match (first, &which) {
        (Ok(Heard::Slot(slot)), _) if slot.yours => Some(slot),
        (Ok(Heard::Slot(slot)), Which::Slot(_)) => {
            return Err(format!(
                "{} is already showing in another window (process {}).",
                slot.name,
                slot.held_by
                    .map_or("unknown".to_string(), |pid| pid.to_string()),
            ));
        }
        (Ok(Heard::Gone(why) | Heard::Refused(why)), Which::Slot(_)) => return Err(why),
        _ => None,
    };
    let title = match (&known, &which) {
        (Some(slot), _) => slot.name.clone(),
        (None, Which::Slot(name)) => name.clone(),
        (None, Which::Next) => "LunaLux Viewer".to_string(),
    };

    let (to_follower, patchers) = mpsc::channel::<Patcher>();
    let (rename_tx, renames) = mpsc::channel::<String>();
    let closing = Arc::new(AtomicBool::new(false));
    let follower = {
        let closing = Arc::clone(&closing);
        let follow = Follow {
            engine: engine.clone(),
            pid,
            name: match (&known, which) {
                (Some(slot), _) => Some(slot.name.clone()),
                (None, Which::Slot(name)) => Some(name),
                (None, Which::Next) => None,
            },
            iface: options.iface.clone(),
            codec_dir: options.codec_dir.clone(),
            showing: None,
            receiving: None,
            problem: None,
            report: false,
            said: Vec::new(),
        };
        std::thread::Builder::new()
            .name("viewer-slot".into())
            .spawn(move || {
                let Ok(patcher) = patchers.recv() else {
                    return follow;
                };
                follow.run(&patcher, &renames, &closing)
            })
            .map_err(|e| format!("starting the thread that follows the slot: {e}"))?
    };

    // Nothing to receive yet, and so nothing opened: no socket, no tap. A
    // window with no picture costs this machine nothing but the window.
    let sources = source::start(&[])?;
    let outcome = app::run(
        sources,
        app::RunOptions {
            who: app::WindowIdentity {
                identity: None,
                iface: options.iface.clone(),
            },
            title: Some(title),
            fullscreen: options.fullscreen,
            on_start: Some(Box::new(move |patcher| {
                let _ = to_follower.send(patcher);
            })),
            rename: Some(Box::new(move |name| {
                let _ = rename_tx.send(name);
            })),
            ..Default::default()
        },
    );

    closing.store(true, Ordering::Relaxed);
    let follow = follower.join().ok();
    // Said rather than left to the engine to notice: a closed window stops
    // the slot's receiver now instead of three seconds from now.
    if let Some(Follow {
        name: Some(name), ..
    }) = &follow
    {
        engine.release(name, pid);
    }
    outcome.map(|_| ())
}

/// The window's side of the conversation with its slot.
struct Follow {
    engine: Engine,
    pid: u32,
    /// Which slot this window is. `None` only while an icon-opened window
    /// is still waiting for an engine to give it one.
    name: Option<String>,
    iface: Option<String>,
    codec_dir: Option<PathBuf>,
    /// The description the window is showing, so an answer that has not
    /// changed changes nothing.
    showing: Option<String>,
    /// The stream set the window was given for it, kept to read its
    /// counters (N-13) — the same set the window draws from, not a second
    /// join. `None` while nothing is being received.
    receiving: Option<RunningSources>,
    /// What went wrong with the description being shown, for the card.
    problem: Option<String>,
    /// Whether the engine has yet to hear about `problem`. Told once.
    report: bool,
    /// What the empty card last said, so it is only sent when it changes.
    said: Vec<String>,
}

impl Follow {
    fn run(mut self, patcher: &Patcher, renames: &Receiver<String>, closing: &AtomicBool) -> Self {
        while !closing.load(Ordering::Relaxed) {
            while let Ok(to) = renames.try_recv() {
                self.rename(patcher, &to);
            }
            if !self.step(patcher) {
                break;
            }
            std::thread::sleep(ASK_EVERY);
        }
        self
    }

    /// One question and whatever the answer means. `false` once the window
    /// has gone.
    fn step(&mut self, patcher: &Patcher) -> bool {
        let heard = match &self.name {
            Some(name) => {
                let report = self.problem.clone().filter(|_| self.report);
                self.report = false;
                let counters = self.counters();
                self.engine.ask(name, self.pid, report, counters)
            }
            None => self.engine.open(self.pid),
        };
        match heard {
            Err(_) => {
                // The engine is not there. A picture already showing keeps
                // showing — the stream is on the wire whether or not the
                // engine is — and the card says why nothing can change.
                self.say(patcher, NO_ENGINE.iter().map(|s| s.to_string()).collect())
            }
            Ok(Heard::Gone(_)) => {
                let name = self.name.clone().unwrap_or_default();
                self.show(patcher, None)
                    && self.say(
                        patcher,
                        vec![
                            format!("{name} was deleted in Settings."),
                            "Close this window, or add it back.".to_string(),
                        ],
                    )
            }
            Ok(Heard::Refused(why)) => self.say(patcher, vec![why]),
            Ok(Heard::Slot(slot)) if !slot.yours => {
                self.show(patcher, None)
                    && self.say(
                        patcher,
                        vec![format!("{} is showing in another window.", slot.name)],
                    )
            }
            Ok(Heard::Slot(slot)) => {
                if self.name.as_deref() != Some(slot.name.as_str()) {
                    self.name = Some(slot.name.clone());
                    if !patcher.retitle(&slot.name) {
                        return false;
                    }
                }
                let mut notes = Vec::new();
                if !self.show(patcher, slot.sdp.as_deref()) {
                    return false;
                }
                if let Some(problem) = &self.problem {
                    notes.push("What was routed here cannot be shown:".to_string());
                    notes.push(problem.clone());
                }
                notes.push(format!("On the network as {}.", slot.label));
                self.say(patcher, notes)
            }
        }
    }

    /// Point the window at `sdp`, or at nothing. `false` once the window
    /// has gone.
    ///
    /// A new engine per description rather than a patch of one: a viewer
    /// window shows one stream, and swapping the whole set is the simplest
    /// honest way to change it. The window shuts the old engine down once
    /// it has stopped drawing from it (`lunalux_view::app`'s retirement).
    fn show(&mut self, patcher: &Patcher, sdp: Option<&str>) -> bool {
        if self.showing.as_deref() == sdp {
            return true;
        }
        let name = self.name.clone().unwrap_or_default();
        let started = match sdp {
            None => source::start(&[]),
            Some(text) => source::start(&[SourceSpec::Live {
                sdp: Some(SdpInput {
                    what: format!("the stream routed to {name}"),
                    text: text.to_string(),
                    name: None,
                }),
                addr: None,
                port: None,
                width: None,
                height: None,
                payload_type: None,
                iface: self.iface.clone(),
                codec_dir: self.codec_dir.clone(),
            }]),
        };
        let sources = match started {
            Ok(sources) => {
                self.problem = None;
                self.report = false;
                self.receiving = (!sources.is_empty()).then(|| sources.clone());
                sources
            }
            Err(problem) => {
                lunalux_log::say!("viewer-dev: {name}: {problem}");
                // Remembered as shown, so it is not retried every half
                // second; the engine hears why on the next question.
                self.problem = Some(problem);
                self.report = true;
                self.showing = sdp.map(str::to_string);
                self.receiving = None;
                return self.show_nothing(patcher);
            }
        };
        let streams = sources.len();
        for stream in sources.streams() {
            lunalux_log::say!("viewer-dev: {name}: {}", stream.description());
        }
        self.showing = sdp.map(str::to_string);
        patcher.patch(
            sources,
            Composition::in_order(Layout::grid(streams), streams),
        )
    }

    /// What this window's stream has delivered so far, for the engine to
    /// turn into the slot's report of what it is getting (N-13). `null`
    /// when nothing is being received — nothing routed, or a stream that
    /// could not be opened — which the engine reads as no signal.
    fn counters(&self) -> Value {
        match self.receiving.as_ref().and_then(|s| s.streams().first()) {
            Some(stream) => counters_json(stream),
            None => Value::Null,
        }
    }

    fn show_nothing(&self, patcher: &Patcher) -> bool {
        match source::start(&[]) {
            Ok(empty) => patcher.patch(empty, Composition::in_order(Layout::grid(0), 0)),
            Err(_) => true,
        }
    }

    /// What the empty card says, sent only when it changes.
    fn say(&mut self, patcher: &Patcher, notes: Vec<String>) -> bool {
        if notes == self.said {
            return true;
        }
        self.said = notes.clone();
        patcher.set_notes(notes)
    }

    fn rename(&mut self, patcher: &Patcher, to: &str) {
        let Some(name) = self.name.clone() else {
            let _ = self.say(
                patcher,
                vec!["This window can be renamed once LunaLux is running.".to_string()],
            );
            return;
        };
        match self.engine.rename(&name, to, self.pid) {
            Ok(Heard::Slot(slot)) => {
                self.name = Some(slot.name.clone());
                let _ = patcher.retitle(&slot.name);
                // Answered on the next question like any other change, so
                // a route that did not follow the rename goes to NO SIGNAL
                // through the same path as an unroute.
            }
            Ok(Heard::Refused(why)) | Ok(Heard::Gone(why)) => {
                let _ = self.say(patcher, vec![why]);
            }
            Err(why) => {
                let _ = self.say(patcher, vec![why]);
            }
        }
    }
}

/// What the engine said.
enum Heard {
    Slot(Slot),
    /// This slot is no longer one of the machine's.
    Gone(String),
    /// A refusal in words (a rename to a name that is taken).
    Refused(String),
}

struct Slot {
    name: String,
    label: String,
    yours: bool,
    held_by: Option<u32>,
    sdp: Option<String>,
}

/// The engine's page, on loopback.
#[derive(Clone)]
struct Engine {
    port: u16,
}

impl Engine {
    fn open(&self, pid: u32) -> Result<Heard, String> {
        self.post("/api/viewers/open", &json!({ "pid": pid }))
    }

    fn ask(
        &self,
        name: &str,
        pid: u32,
        problem: Option<String>,
        counters: Value,
    ) -> Result<Heard, String> {
        self.post(
            "/api/viewers/ask",
            &json!({ "name": name, "pid": pid, "problem": problem, "counters": counters }),
        )
    }

    fn rename(&self, name: &str, to: &str, pid: u32) -> Result<Heard, String> {
        self.post(
            "/api/viewers/rename",
            &json!({ "name": name, "to": to, "pid": pid }),
        )
    }

    fn release(&self, name: &str, pid: u32) {
        let _ = self.post("/api/viewers/release", &json!({ "name": name, "pid": pid }));
    }

    /// One request. `Err` is "the engine is not there"; anything it said,
    /// refusals included, is an `Ok`.
    fn post(&self, path: &str, body: &Value) -> Result<Heard, String> {
        let answer = post(self.port, path, &body.to_string())?;
        if answer.get("gone").and_then(Value::as_bool) == Some(true) {
            return Ok(Heard::Gone(text(&answer, "error")));
        }
        if let Some(error) = answer.get("error").and_then(Value::as_str) {
            return Ok(Heard::Refused(error.to_string()));
        }
        Ok(Heard::Slot(Slot {
            name: text(&answer, "name"),
            label: text(&answer, "label"),
            yours: answer.get("yours").and_then(Value::as_bool) == Some(true),
            held_by: answer
                .get("held_by")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok()),
            sdp: answer
                .get("feed")
                .and_then(|feed| feed.get("sdp"))
                .and_then(Value::as_str)
                .map(str::to_string),
        }))
    }
}

/// One stream's running totals, spelled as the engine's `/api/viewers/ask`
/// reads them (`lunalux-bench`'s `counters_of`): the node service's
/// `Counters`, field for field.
///
/// A compressed stream's own counters where it has them — its frame count
/// is every frame delivered, damaged or not, where the shared snapshot's
/// mapping would count a damaged one twice.
fn counters_json(stream: &RunningSource) -> Value {
    match stream.coded_stats() {
        Some(coded) => json!({
            "payload_bytes": coded.rx.bytes,
            "packets": coded.rx.packets,
            "frames": coded.frames_delivered,
            "packets_lost": coded.packets_lost,
            "frames_damaged": coded.frames_damaged,
        }),
        None => {
            let stats = stream.stats();
            json!({
                "payload_bytes": stats.rx.bytes,
                "packets": stats.rx.packets,
                "frames": stats.frames_completed + stats.frames_damaged,
                "packets_lost": stats.packets_lost,
                "frames_damaged": stats.frames_damaged,
            })
        }
    }
}

/// Reports every stream's counters to the engine on the same half-second
/// beat a slot window asks with, for a Watch window (`viewer-dev --sdp`,
/// N-14). There is nothing to ask — a Watch window already knows what to
/// show — so this only tells the engine what arrived, keyed by each
/// stream's own [`RunningSource::label`] (the SDP's session name), which
/// is the same channel name `lunalux-bench`'s watch module gave it.
///
/// Best effort and silent, forever, on its own thread: a Watch window run
/// by hand with no engine behind it works exactly as it always has. This
/// only makes its Utilization row measured when `lunalux-bench` is there
/// to read the report, and a report for a channel no Watch session is
/// currently showing is simply ignored on the other end
/// (`App::report_watch`).
pub fn spawn_watch_reporter(port: u16, streams: Vec<Arc<RunningSource>>) {
    if streams.is_empty() {
        return;
    }
    std::thread::Builder::new()
        .name("watch-report".into())
        .spawn(move || loop {
            let reports: Vec<Value> = streams
                .iter()
                .map(|stream| json!({ "key": stream.label(), "counters": counters_json(stream) }))
                .collect();
            let _ = post(
                port,
                "/api/watch/report",
                &json!({ "reports": reports }).to_string(),
            );
            std::thread::sleep(ASK_EVERY);
        })
        .expect("a thread for the watch report");
}

fn text(value: &Value, field: &str) -> String {
    value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A JSON POST to `127.0.0.1:port`, and the JSON that comes back.
///
/// Hand-rolled for the reason `lunalux-node-service`'s client is: one
/// request shape, to a server in this project, on loopback — nothing an
/// HTTP crate adds is wanted here.
fn post(port: u16, path: &str, body: &str) -> Result<Value, String> {
    let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, PATIENCE)
        .map_err(|e| format!("LunaLux is not answering on {address}: {e}"))?;
    stream
        .set_read_timeout(Some(PATIENCE))
        .and_then(|()| stream.set_write_timeout(Some(PATIENCE)))
        .map_err(|e| format!("{address}: {e}"))?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("{address}: {e}"))?;
    let mut reply = String::new();
    stream
        .read_to_string(&mut reply)
        .map_err(|e| format!("{address}: {e}"))?;
    let (head, json) = reply
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("{address} answered with something that is not HTTP"))?;
    if !head.starts_with("HTTP/1.1 2") && !head.starts_with("HTTP/1.1 4") {
        return Err(format!(
            "{address} answered {}",
            head.lines().next().unwrap_or("")
        ));
    }
    serde_json::from_str(json).map_err(|e| format!("{address} answered with bad JSON: {e}"))
}
