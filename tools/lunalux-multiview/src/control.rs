//! What the wall is running, and the one place that changes it (MV-10).
//!
//! Three doors reach a running wall's settings — its settings page, its
//! `/api/v1/wall` API, and the menu in its window — and all three come
//! here, to one thread that owns the running state outright:
//!
//! ```text
//!   page / API ─▶ Command::Apply(patch) ─┐
//!   window menu ─▶ Command::Menu(id) ────┼─▶ control thread ─▶ outputs (start, stop, restart)
//!   window keys ─▶ ChromeState ──────────┘        │           ─▶ tiles (layout, names)
//!                    (watched, not sent)          │           ─▶ window (title, fullscreen, sinks)
//!                                                 └─▶ walls/<id>.json
//! ```
//!
//! One owner rather than a lock around shared state because the changes
//! have side effects that must not interleave: stopping an output and
//! starting its replacement on the same group is a sequence, and two of
//! them racing would put two senders on one destination.
//!
//! # What is saved
//!
//! A saved wall keeps two copies of its settings: what is **running**,
//! and what is **on disk**. They differ exactly when the command line
//! overrode something for this run (`--wall 1 --resend-size 1280x720`):
//! the flag wins for this run and the file keeps what the operator saved.
//! A change from the page or the menu is applied to both, because that is
//! the operator deciding — the owner's "a flag given on the command line
//! wins for that run", and not beyond it.
//!
//! # Changes are all or nothing, as far as they can be
//!
//! A change is validated whole before anything happens (a typo in one
//! field refuses the lot). Then the one kind of side effect that can fail
//! for reasons outside the request — starting an output: no codec, no
//! surfaces, a socket that will not open — goes first, and a failure
//! there refuses the change with the reason and puts the output back as
//! it was. Everything after that cannot fail in ways worth refusing for.

use std::collections::BTreeMap;
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_view::app::WindowHandle;
use lunalux_view::audio::Speakers;
use lunalux_view::chrome::{
    ChromeState, MenuItem, MenuKind, WallMenu, MONITOR_CHOICE, MONITOR_NONE,
};
use lunalux_view::layout::Layout;
use lunalux_view::resend::WallSink;

use crate::resend::{ReSendOptions, Resend};
use crate::resend20::{ReSend20, ReSend20Options};
use crate::resend30::{ReSend30, ReSend30Options};
use crate::saved::{
    mix_json, pair_alone, Mix, Rate, TileKind, Unknown, WallLock, WallSettings, WallStore,
};
use crate::tiles;

/// How often the control thread looks at the window's switches when
/// nothing has been asked of it.
const TICK: Duration = Duration::from_millis(250);

/// How long a replaced output is given to be let go of by the render
/// thread before it is set aside instead of torn down.
const RELEASE_WAIT: Duration = Duration::from_secs(2);

/// A window dragged or resized is saved this long after it settles, not on
/// every step of the drag (V-07; Viewer's number).
const PLACE_SETTLES: Duration = Duration::from_secs(1);

/// Whether this build can send the wall anywhere: the compositor the
/// outputs draw through is built on macOS (ADR 0025) and, since LX-11,
/// Linux.
pub const OUTPUTS_AVAILABLE: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// Why an output cannot be switched on here.
pub const OUTPUTS_UNAVAILABLE: &str =
    "The wall's outputs need macOS or Linux: the compositor they \
     are drawn through is built there only (ADR 0025, LX-11). This wall still receives and shows.";

/// Everything the control thread needs that is not a setting.
pub struct Context {
    /// Where the machine's node registration service answers.
    pub node_service_port: u16,
    pub codec_dir: Option<PathBuf>,
    /// The interface the machine's settings name, for an output told none.
    pub machine_interface: Option<String>,
    /// Keys the outputs are registered under, before the wall's prefix.
    pub resend_key: String,
    pub resend20_key: String,
    pub no_resend_nmos: bool,
    pub no_resend20_nmos: bool,
    /// Whether outputs start transmitting or wait for a controller.
    pub resend_idle: bool,
    pub resend20_idle: bool,
    /// MV-11: the sound output's key, and its two switches.
    pub resend30_key: String,
    pub no_resend30_nmos: bool,
    pub resend30_idle: bool,
    /// The machine's settings file, for the page's "where is this saved".
    pub config_path: PathBuf,
    /// This executable and the arguments to reopen this wall with, for
    /// the page's "Restart the wall".
    pub reopen: Vec<String>,
    /// Whether the wall runs with no window (MV-14). Its "open at login"
    /// is then the engine's to act on — it starts the wall with the
    /// machine — and no login item is written for a desktop it has not
    /// got.
    pub headless: bool,
    /// Whose wall this is, when it was started to stop with its starter
    /// (`--watch-parent`: an engine keeping a headless machine's walls,
    /// MV-14). Restart hands it on, so the wall that takes this one's place
    /// stops with the engine too. Never written into a login item, where a
    /// process id would be stale by the next login.
    pub watch_parent: Option<u32>,
    /// What this machine's node puts in front of every label the wall
    /// registers — `studio-mac · ` — so the page shows a tile's NMOS name
    /// as a controller lists it (N-28). Empty with no machine name.
    pub machine_prefix: String,
}

/// A saved wall's disk half: where it lives, what the file says, and the
/// claim that makes this process the only one with it open.
pub struct Saved {
    pub store: WallStore,
    pub on_disk: WallSettings,
    pub lock: WallLock,
}

/// What a start-up asks for.
pub struct Setup {
    pub settings: WallSettings,
    pub saved: Option<Saved>,
    /// The tiles as the wall opened with them — layout, names, identity.
    pub wall: tiles::Wall,
    /// How to change the tiles while the wall is up; `None` with no NMOS.
    pub tiles: Option<Sender<tiles::Change>>,
    pub board: tiles::Board,
    pub chrome: Arc<ChromeState>,
    /// MV-11: what is heard, shared with the tiles' patch thread.
    pub ears: tiles::Ears,
    pub context: Context,
    /// Whether an output that will not start is the end of the run (a wall
    /// opened from the command line, where `--resend` was asked for) or a
    /// sentence on the page (a saved wall, which opens whatever happens).
    pub outputs_must_start: bool,
}

/// What the page, the API and the menu send the control thread.
pub enum Command {
    Describe(Sender<Value>),
    Apply(Value, Sender<Result<Value, String>>),
    Restart(Sender<Result<Value, String>>),
    Sdp(&'static str, Sender<Option<String>>),
    /// The window, for a snapshot of it (MV-14). Handed out rather than
    /// asked for here, so the control thread never waits for a pass.
    Snapshot(Sender<Option<WindowHandle>>),
    Menu(String),
    /// The window is open; this is how to reach it.
    Window(WindowHandle),
    Page(u16),
    /// Close the window without asking (MV-24): a termination signal, never
    /// the menu's Quit, which is allowed to ask.
    Quit,
    Stop,
}

/// A handle on the control thread, cheap to clone: the page's workers and
/// the menu each hold one.
#[derive(Clone)]
pub struct Handle {
    tx: Sender<Command>,
}

impl Handle {
    /// The wall as the page and the API see it.
    pub fn describe(&self) -> Option<Value> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Command::Describe(tx)).ok()?;
        rx.recv_timeout(Duration::from_secs(5)).ok()
    }

    /// Change what `patch` names. Waits for the answer, because the
    /// answer is the point: an automation system asked for an output at
    /// 4K and needs to know whether it got one.
    pub fn apply(&self, patch: Value) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(Command::Apply(patch, tx))
            .map_err(|_| "the wall is closing".to_string())?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| "the wall did not answer in time".to_string())?
    }

    /// Close this wall and open it again, for the settings that only take
    /// effect when it opens.
    pub fn restart(&self) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(Command::Restart(tx))
            .map_err(|_| "the wall is closing".to_string())?;
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| "the wall did not answer in time".to_string())?
    }

    /// An output's SDP, while it is running.
    pub fn sdp(&self, which: &'static str) -> Option<String> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Command::Sdp(which, tx)).ok()?;
        rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
    }

    /// What the wall shows, as a PNG (MV-14): its page's picture of it, and
    /// the only one a headless wall has.
    pub fn snapshot(&self) -> Result<Vec<u8>, String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .send(Command::Snapshot(tx))
            .map_err(|_| "the wall is closing".to_string())?;
        let window = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "the wall did not answer in time".to_string())?
            .ok_or_else(|| "the wall is still opening".to_string())?;
        window
            .snapshot()
            .ok_or_else(|| "the wall is closing".to_string())?
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "the wall did not draw a snapshot in time".to_string())?
    }

    /// A handle nothing answers, and the other end of it — for a test of
    /// something that only needs to hold one.
    #[cfg(test)]
    pub fn detached() -> (Self, Receiver<Command>) {
        let (tx, rx) = mpsc::channel();
        (Self { tx }, rx)
    }

    /// The window is open; this is how to reach it.
    pub fn window_opened(&self, patcher: WindowHandle) {
        let _ = self.tx.send(Command::Window(patcher));
    }

    /// The settings page is up, on this port.
    pub fn page_opened(&self, port: u16) {
        let _ = self.tx.send(Command::Page(port));
    }

    /// Close the wall's window without asking (MV-24) — a termination
    /// signal's quit, never the one the menu's Quit can put up a prompt
    /// for. `false` means nothing was there to hear it (the wall is
    /// already gone some other way).
    pub fn quit(&self) -> bool {
        self.tx.send(Command::Quit).is_ok()
    }
}

/// The running control thread.
pub struct Control {
    handle: Handle,
    menu: Arc<Mutex<Vec<MenuItem>>>,
    thread: Option<JoinHandle<Controller>>,
}

impl Control {
    /// Start the wall's outputs as its settings say, then the thread that
    /// keeps them. Returns the sinks the window composes into from its
    /// first frame.
    pub fn start(setup: Setup) -> Result<(Self, Vec<Box<dyn WallSink>>), String> {
        let menu = Arc::new(Mutex::new(Vec::new()));
        let mut controller = Controller {
            settings: setup.settings,
            saved: setup.saved,
            wall: setup.wall,
            tiles: setup.tiles,
            board: setup.board,
            chrome: Arc::clone(&setup.chrome),
            seen: setup.chrome.generation(),
            place: None,
            context: setup.context,
            ears: setup.ears,
            resend: None,
            resend20: None,
            resend30: None,
            speakers: None,
            problems: BTreeMap::new(),
            retired: Vec::new(),
            patcher: None,
            page_port: None,
            menu: Arc::clone(&menu),
            restart_needed: Vec::new(),
            codecs: Vec::new(),
            restarting: false,
            quit_asked: false,
        };
        controller.codecs = available_codecs(controller.context.codec_dir.as_deref());

        for which in [Which::Resend, Which::Resend20] {
            if !controller.output(which).enabled {
                continue;
            }
            if let Err(problem) = controller.start_output(which) {
                if setup.outputs_must_start {
                    return Err(problem);
                }
                lunalux_log::say!("lunalux-multiview: {problem}");
                controller.problems.insert(which.field(), problem);
            }
        }
        // MV-11: the sound output, after the pictures — its description is
        // cut from the uncompressed picture's session.
        if controller.settings.resend30.enabled {
            if let Err(problem) = controller.start_sound() {
                if setup.outputs_must_start {
                    return Err(problem);
                }
                lunalux_log::say!("lunalux-multiview: {problem}");
                controller.problems.insert(SOUND, problem);
            }
        }
        // A click on a tile, or its number, chooses what is heard; and what
        // was heard when the wall was saved is heard again.
        controller.chrome.set_monitoring(true);
        controller.hear();
        controller.reconcile_login_item();
        controller.refresh_menu();
        let sinks = controller.sinks();

        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("lunalux-multiview-control".into())
            .spawn(move || {
                controller.run(&rx);
                controller
            })
            .map_err(|e| format!("starting the wall's control thread: {e}"))?;
        Ok((
            Self {
                handle: Handle { tx },
                menu,
                thread: Some(thread),
            },
            sinks,
        ))
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// The menu lines the window shows, answered from what the control
    /// thread last published, so the window thread never waits for it.
    pub fn menu(&self) -> Box<dyn WallMenu> {
        Box::new(Menu {
            items: Arc::clone(&self.menu),
            tx: self.handle.tx.clone(),
        })
    }

    /// Stop the thread and hand back the outputs, so their numbers can be
    /// printed before they are taken down.
    pub fn stop(mut self) -> Outputs {
        let _ = self.handle.tx.send(Command::Stop);
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(mut controller)) => Outputs {
                resend: controller.resend.take(),
                resend20: controller.resend20.take(),
                resend30: controller.resend30.take(),
            },
            _ => Outputs::default(),
        }
    }
}

/// The wall's outputs at the end of a run, for their numbers.
#[derive(Default)]
pub struct Outputs {
    pub resend: Option<Resend>,
    pub resend20: Option<ReSend20>,
    /// MV-11: the sound output.
    pub resend30: Option<ReSend30>,
}

/// The sound output's field (MV-11), where a problem is filed under it.
const SOUND: &str = "resend30";

/// The wall's two outputs, by the name their settings go by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Resend,
    Resend20,
}

impl Which {
    fn field(self) -> &'static str {
        match self {
            Which::Resend => "resend",
            Which::Resend20 => "resend20",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Which::Resend => "Compressed output (ST 2110-22)",
            Which::Resend20 => "Uncompressed output (ST 2110-20)",
        }
    }
}

/// An output that has been replaced and is waiting for the render thread
/// to let go of it before it is taken down.
enum Retired {
    Resend(Resend),
    Resend20(ReSend20),
}

impl Retired {
    fn released(&self) -> bool {
        match self {
            Retired::Resend(r) => r.released(),
            Retired::Resend20(r) => r.released(),
        }
    }
}

/// The control thread's state.
struct Controller {
    /// What is running.
    settings: WallSettings,
    saved: Option<Saved>,
    wall: tiles::Wall,
    tiles: Option<Sender<tiles::Change>>,
    board: tiles::Board,
    chrome: Arc<ChromeState>,
    /// The chrome generation last saved.
    seen: u64,
    /// V-07: the window's place as last seen, and since when — saved once
    /// it has stayed put for [`PLACE_SETTLES`].
    place: Option<(lunalux_view::chrome::WindowPlace, Instant)>,
    context: Context,
    /// MV-11: what is heard, shared with the tiles' patch thread.
    ears: tiles::Ears,
    resend: Option<Resend>,
    resend20: Option<ReSend20>,
    /// MV-11: the sound output.
    resend30: Option<ReSend30>,
    /// MV-31: the machine's sound device, playing the mix — open while
    /// anything is heard.
    speakers: Option<Speakers>,
    /// Why an output that should be on is not, by field.
    problems: BTreeMap<&'static str, String>,
    retired: Vec<Retired>,
    /// The window, once it is open — never a `Patcher`, which would keep
    /// the wall's first set of streams alive for as long as this thread.
    patcher: Option<WindowHandle>,
    page_port: Option<u16>,
    menu: Arc<Mutex<Vec<MenuItem>>>,
    /// Settings changed on the page that take effect when the wall opens.
    restart_needed: Vec<String>,
    codecs: Vec<String>,
    restarting: bool,
    /// A termination signal asked to quit before the window was open
    /// (MV-24): closed the moment it is.
    quit_asked: bool,
}

impl Controller {
    fn run(&mut self, commands: &Receiver<Command>) {
        loop {
            match commands.recv_timeout(TICK) {
                Ok(Command::Describe(reply)) => {
                    let _ = reply.send(self.describe());
                }
                Ok(Command::Apply(patch, reply)) => {
                    let answer = self.apply(&patch).map(|()| self.describe());
                    let _ = reply.send(answer);
                }
                Ok(Command::Restart(reply)) => {
                    let _ = reply.send(self.restart().map(|()| self.describe()));
                }
                Ok(Command::Sdp(which, reply)) => {
                    let sdp = match which {
                        "resend" => self.resend.as_ref().map(Resend::sdp),
                        "resend20" => self.resend20.as_ref().map(ReSend20::sdp),
                        "resend30" => self.resend30.as_ref().map(ReSend30::sdp),
                        _ => None,
                    };
                    let _ = reply.send(sdp);
                }
                Ok(Command::Snapshot(reply)) => {
                    let _ = reply.send(self.patcher.clone());
                }
                Ok(Command::Menu(id)) => self.menu_choice(&id),
                Ok(Command::Window(patcher)) => {
                    // Whatever the page changed while the window was still
                    // opening, the window now catches up with.
                    patcher.set_walls(self.sinks());
                    if self.quit_asked {
                        // A signal arrived before the window existed: close
                        // it the moment it does, rather than letting it show.
                        patcher.close();
                    }
                    self.patcher = Some(patcher);
                }
                Ok(Command::Page(port)) => {
                    self.page_port = Some(port);
                    self.refresh_menu();
                }
                Ok(Command::Quit) => {
                    self.quit_asked = true;
                    // With no window yet, `Command::Window` above closes it
                    // the moment it opens.
                    if let Some(patcher) = &self.patcher {
                        patcher.close();
                    }
                }
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.follow_the_window();
            self.keep_the_place(Instant::now());
            self.retired.retain(|old| !old.released());
            // MV-11: the heard tile's sound opens on the patch thread, and
            // how many pairs it has is only known then.
            self.refresh_menu();
        }
    }

    // -------------------------------------------------------- the window

    /// The window's switches changed — a key, the menu — so the outputs
    /// follow and the file remembers.
    fn follow_the_window(&mut self) {
        let generation = self.chrome.generation();
        if generation == self.seen {
            return;
        }
        self.seen = generation;
        let window = json!({
            "labels": self.chrome.labels(),
            "stats": self.chrome.stats(),
            "fullscreen": self.chrome.fullscreen(),
        });
        // Only what actually moved is saved: a wall opened `--fullscreen`
        // reports fullscreen when its window opens, and that is this run's
        // flag, not something the operator did to the saved wall.
        let Ok(changed) = self.settings.apply(&window, Unknown::Refuse) else {
            return;
        };
        if changed.is_empty() {
            return;
        }
        let mut patch = serde_json::Map::new();
        for field in &changed {
            if let Some(value) = window.get(field) {
                patch.insert(field.clone(), value.clone());
            }
        }
        self.follow_labels();
        self.save(&Value::Object(patch));
        self.refresh_menu();
    }

    /// V-07: where the window is and how big, saved once it settles, so
    /// the wall opens there next time. (the-brain's wall reopened at the
    /// layout's size, wherever GNOME put it: nothing had ever saved it.)
    fn keep_the_place(&mut self, now: Instant) {
        let Some(place) = self.chrome.place() else {
            return;
        };
        match self.place {
            Some((seen, _)) if seen != place => self.place = Some((place, now)),
            None => self.place = Some((place, now)),
            Some((_, since)) if now.saturating_duration_since(since) < PLACE_SETTLES => {}
            Some(_) => {
                // Wayland never says where a window is: keep a position
                // saved under another window system rather than forget it.
                let position = place
                    .position
                    .or(self.settings.window.and_then(|w| w.position));
                let place = lunalux_view::chrome::WindowPlace { position, ..place };
                if self.settings.window == Some(place) {
                    return;
                }
                self.settings.window = Some(place);
                let mut window = json!({
                    "width": place.size.0,
                    "height": place.size.1,
                });
                if let Some((x, y)) = place.position {
                    window["x"] = json!(x);
                    window["y"] = json!(y);
                }
                self.save(&json!({ "window": window }));
            }
        }
    }

    /// Put each output's burnt-in words where the wall's switch and the
    /// output's own say.
    fn follow_labels(&self) {
        let on = self.settings.labels;
        if let Some(resend) = &self.resend {
            resend.set_labels(on && self.settings.resend.labels);
        }
        if let Some(resend20) = &self.resend20 {
            resend20.set_labels(on && self.settings.resend20.labels);
        }
    }

    fn menu_choice(&mut self, id: &str) {
        let outcome = match id {
            "resend" | "resend20" => {
                let on = !self.running(if id == "resend" {
                    Which::Resend
                } else {
                    Which::Resend20
                });
                self.apply(&json!({ id: { "enabled": on } }))
            }
            "rate" => {
                let next = match self.settings.rate {
                    Rate::Full => Rate::Half,
                    Rate::Half => Rate::Full,
                };
                self.apply(&json!({ "rate": next.as_str() }))
            }
            "page" => {
                self.open_page();
                Ok(())
            }
            // MV-11, MV-31: a click on a tile, or its number: hear its pair
            // alone — or, when that is what is heard already, nothing.
            id if id.starts_with(MONITOR_CHOICE) => {
                let key = &id[MONITOR_CHOICE.len()..];
                let alone = pair_alone(key, self.settings.pair, self.channels_of(key));
                let next = match self.settings.mix == alone {
                    true => Mix::new(),
                    false => alone,
                };
                self.apply(&json!({ "mix": mix_json(&next) }))
            }
            MONITOR_NONE => self.apply(&json!({ "mix": {} })),
            // The next pair of the one tile heard.
            "pair" => match self.lone_tile() {
                Some((key, pair, pairs)) => {
                    let next = (pair + 1) % pairs.max(1);
                    let alone = pair_alone(&key, next, self.channels_of(&key));
                    self.apply(&json!({ "pair": next, "mix": mix_json(&alone) }))
                }
                None => Ok(()),
            },
            "resend30" => {
                let on = self.resend30.is_none();
                self.apply(&json!({ "resend30": { "enabled": on } }))
            }
            _ => Ok(()),
        };
        if let Err(problem) = outcome {
            lunalux_log::say!("lunalux-multiview: {problem}");
        }
        self.refresh_menu();
    }

    /// The settings page, in the machine's browser.
    fn open_page(&self) {
        let Some(port) = self.page_port else {
            return;
        };
        let url = format!("http://127.0.0.1:{port}/");
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut command = std::process::Command::new(opener);
        command.arg(&url);
        lunalux_view::termination::release_held_signals(&mut command);
        if let Err(e) = command.spawn() {
            lunalux_log::say!("lunalux-multiview: could not open {url} ({opener}: {e})");
        }
    }

    fn refresh_menu(&self) {
        let mut items = Vec::new();
        for which in [Which::Resend, Which::Resend20] {
            let output = self.output(which);
            let (kind, detail) = if !OUTPUTS_AVAILABLE {
                (
                    MenuKind::Unavailable,
                    Some("Needs macOS or Linux.".to_string()),
                )
            } else {
                let running = self.running(which);
                let detail = match (running, self.problems.get(which.field())) {
                    (false, Some(problem)) => Some(first_sentence(problem)),
                    (true, _) if !self.transmitting(which) => {
                        Some("Stopped by a controller.".to_string())
                    }
                    // "to", not an arrow: the window's font has no "→",
                    // and drew it as a box (MV-17's snapshot).
                    _ => Some(format!(
                        "{}x{} {} to {}:{}",
                        output.width,
                        output.height,
                        output.fps_at(self.settings.rate),
                        output.group,
                        output.port
                    )),
                };
                (MenuKind::Toggle(running), detail)
            };
            items.push(MenuItem {
                id: which.field().to_string(),
                label: which.describe().to_string(),
                detail,
                kind,
            });
        }
        // MV-11, MV-31: what is heard, and the sound output. The line
        // silences the mix; a click on a tile or its number hears that
        // tile's pair alone; the page's matrix mixes.
        let heard = self.heard_tiles();
        items.push(MenuItem {
            id: MONITOR_NONE.to_string(),
            label: match heard.as_slice() {
                [] => "Sound".to_string(),
                [one] => format!("Sound: {one}"),
                many => format!("Sound: {} tiles", many.len()),
            },
            detail: Some(match heard.is_empty() {
                false => "Click here for none, or a tile to hear it alone".to_string(),
                true => "Click a tile, or press its number, to hear it".to_string(),
            }),
            kind: MenuKind::Toggle(!self.settings.mix.is_empty()),
        });
        if let Some((_, pair, pairs)) = self.lone_tile().filter(|(_, _, pairs)| *pairs > 1) {
            let first = pair * 2 + 1;
            items.push(MenuItem {
                id: "pair".to_string(),
                label: format!("Channels {first}–{}", first + 1),
                detail: Some(format!("Next pair of {}", pairs * 2)),
                kind: MenuKind::Action,
            });
        }
        let output = &self.settings.resend30;
        items.push(MenuItem {
            id: SOUND.to_string(),
            label: "Sound output (ST 2110-30)".to_string(),
            detail: Some(match (&self.resend30, self.problems.get(SOUND)) {
                (None, Some(problem)) => first_sentence(problem),
                (Some(sound), _) if !sound.enabled() => "Stopped by a controller.".to_string(),
                _ => format!(
                    "{} to {}:{}",
                    output.shape.as_str(),
                    output.group,
                    output.port
                ),
            }),
            kind: MenuKind::Toggle(self.resend30.is_some()),
        });
        // MV-20: the owner's "performance mode", beside the outputs it
        // also slows.
        items.push(MenuItem {
            id: "rate".to_string(),
            label: "Half rate".to_string(),
            detail: Some(rate_detail(self.settings.rate).to_string()),
            kind: MenuKind::Toggle(self.settings.rate == Rate::Half),
        });
        if let Some(port) = self.page_port {
            items.push(MenuItem {
                id: "page".to_string(),
                label: "Settings…".to_string(),
                detail: Some(format!("http://127.0.0.1:{port}/")),
                // What ⌘, (Ctrl+,) and the menu bar's Settings… open (MV-17).
                kind: MenuKind::Settings,
            });
        }
        *self.menu.lock().unwrap_or_else(|p| p.into_inner()) = items;
    }

    // ------------------------------------------------------------ changes

    /// Why `next` may not move an output onto its new group, or `None`
    /// (ADR 0037, N-29): every output whose group this change moves is
    /// checked against the network through the machine's engine, and a
    /// group somebody else has is refused naming them. With no engine to
    /// ask, nothing is known and the change goes ahead, as before N-29.
    fn group_refusal(&self, next: &WallSettings) -> Option<String> {
        let now = &self.settings;
        let moves = [
            (
                now.resend.group,
                next.resend.group,
                next.resend.port,
                next.resend_label(),
            ),
            (
                now.resend20.group,
                next.resend20.group,
                next.resend20.port,
                next.resend20_label(),
            ),
            (
                now.resend30.group,
                next.resend30.group,
                next.resend30.port,
                next.resend30_label(),
            ),
        ];
        moves
            .into_iter()
            .filter(|(was, group, _, _)| was != group)
            .find_map(|(_, group, port, label)| {
                let check = lunalux_node_service::groups::check(
                    self.context.node_service_port,
                    SocketAddrV4::new(group, port),
                    &label,
                )
                .ok()?;
                (!check.is_free()).then(|| {
                    format!(
                        "{}\nPick another group, or use it anyway.",
                        check.sentence()
                    )
                })
            })
    }

    fn apply(&mut self, patch: &Value) -> Result<(), String> {
        let mut patch = patch.clone();
        // N-29: the operator saw who has a group and means it anyway. One
        // change's answer, never a setting.
        let use_anyway = patch
            .as_object_mut()
            .and_then(|fields| fields.remove("use_anyway"))
            .and_then(|anyway| anyway.as_bool())
            .unwrap_or(false);
        // A layout typed on the page arrives as text and is saved as the
        // wall's own layout file before the setting names it.
        if let Some(text) = patch
            .as_object_mut()
            .and_then(|fields| fields.remove("layout_text"))
        {
            let file = self.save_layout_text(&text)?;
            patch["layout"] = json!(file);
        }

        // MV-11's `sound`: one tile's pair alone, decided here where the
        // tile's channels are known (a lone last channel in both ears, a
        // pair past the last wrapping round).
        if let Some(key) = patch.get("sound").and_then(Value::as_str) {
            let key = key.trim().to_string();
            let pair = patch
                .get("pair")
                .and_then(Value::as_u64)
                .map_or(self.settings.pair, |pair| pair.min(31) as u32);
            let alone = pair_alone(&key, pair, self.channels_of(&key));
            if let Some(fields) = patch.as_object_mut() {
                fields.remove("sound");
                fields.insert("mix".into(), mix_json(&alone));
            }
        }

        let mut next = self.settings.clone();
        let changed = next.apply(&patch, Unknown::Refuse)?;
        if !use_anyway {
            if let Some(why) = self.group_refusal(&next) {
                return Err(why);
            }
        }
        if changed.is_empty() {
            // Nothing changes in this run, but the file may still differ:
            // a value this run's command line set (`--page-port`), now
            // chosen on the page, is the operator deciding, and is kept.
            // Before MV-14 it was dropped without a word.
            self.save(&patch);
            return Ok(());
        }

        if (changed.iter().any(|f| f == "resend" || f == "resend20"))
            && !OUTPUTS_AVAILABLE
            && (next.resend.enabled || next.resend20.enabled)
        {
            return Err(OUTPUTS_UNAVAILABLE.to_string());
        }
        let outputs_change = changed.iter().any(|f| f == "resend" || f == "resend20");
        if outputs_change && self.patcher.is_none() {
            // The window still has the sinks it was started with on their
            // way to it; replacing their senders now could tear one down
            // under a render thread about to pick it up.
            return Err("The wall is still opening. Try again in a moment.".to_string());
        }
        let tiles_change = changed
            .iter()
            .any(|f| f == "layout" || f == "tile_names" || f == "tile_kinds");
        if tiles_change && self.tiles.is_none() {
            return Err(
                "This wall was opened with --no-nmos, so its tiles are fixed for this \
                        run. Open it without --no-nmos to change its layout."
                    .to_string(),
            );
        }
        if changed.iter().any(|f| f == "open_at_login") && !next.is_saved() {
            return Err(
                "Only a saved wall can open at login. This one was opened from the \
                        command line; open it with --wall to save it."
                    .to_string(),
            );
        }
        // The layout is checked before anything moves, because a layout
        // that does not read is a typo in the request.
        let layout = if tiles_change {
            Some(self.layout_for(&next)?)
        } else {
            None
        };

        // Outputs first: the one side effect that fails for reasons of the
        // world rather than of the request. One that will not start puts
        // back every output this change had already moved, as it was.
        //
        // MV-20: a new rate moves every running output left on "auto" — it
        // sends at the rate's fps, and a stream's rate is in its SDP, so
        // it starts again at the new one. An output with its own fps is
        // not touched: its setting wins.
        let before = self.settings.clone();
        let rate_changed = changed.iter().any(|f| f == "rate");
        self.settings.rate = next.rate;
        let mut moved: Vec<Which> = Vec::new();
        for which in [Which::Resend, Which::Resend20] {
            let output = next_output(&next, which);
            let follows_rate = rate_changed && output.enabled && output.fps.is_none();
            if !changed.iter().any(|f| f == which.field()) && !follows_rate {
                continue;
            }
            *self.output_mut(which) = next_output(&next, which).clone();
            moved.push(which);
            if let Err(problem) = self.restart_output(which) {
                self.settings.rate = before.rate;
                for back in moved {
                    *self.output_mut(back) = next_output(&before, back).clone();
                    if let Err(again) = self.restart_output(back) {
                        self.problems.insert(back.field(), again);
                    }
                }
                self.refresh_menu();
                return Err(problem);
            }
        }

        // Nothing below here refuses.
        let name_changed = changed.iter().any(|f| f == "name");
        self.settings = next;
        // N-28: an output nobody named is named for its wall, and a
        // running one takes the wall's new name on the network without
        // its stream stopping — one restarted above too, which started
        // while the settings still had the old name.
        if name_changed {
            if let Some(resend) = &self.resend {
                resend.relabel(&self.settings.resend_label());
            }
            if let Some(resend20) = &self.resend20 {
                resend20.relabel(&self.settings.resend20_label());
            }
            if let Some(sound) = &self.resend30 {
                sound.relabel(&self.settings.resend30_label());
            }
        }

        // MV-11: the sound output follows its own settings, and the
        // uncompressed picture whose session its description is cut from;
        // what is heard follows the heard tile and its pair.
        let sound_moves = changed.iter().any(|f| f == "resend30")
            || (changed.iter().any(|f| f == "resend20") && self.settings.resend30.enabled);
        if sound_moves {
            self.restart_sound();
        } else if changed.iter().any(|f| f == "mix") {
            self.hear();
        }

        if changed.iter().any(|f| f == "labels") {
            self.chrome.set_labels(self.settings.labels);
        }
        if changed.iter().any(|f| f == "umd") {
            self.chrome.set_umd_lines(self.settings.umd);
        }
        if changed.iter().any(|f| f == "stats") {
            self.chrome.set_stats(self.settings.stats);
        }
        if rate_changed {
            self.chrome.set_half_rate(self.settings.rate == Rate::Half);
        }
        // The window's own report of these comes back through the
        // chrome; it is the page's change, already applied here, so it is
        // not a reason to save twice.
        self.seen = self.chrome.generation();
        self.follow_labels();
        if changed.iter().any(|f| f == "fullscreen") {
            if let Some(patcher) = &self.patcher {
                patcher.set_fullscreen(self.settings.fullscreen);
            }
        }
        if name_changed || layout.is_some() {
            let layout = match layout {
                Some(layout) => layout,
                None => self.wall.layout().clone(),
            };
            let wall = self.wall.with_layout(layout);
            // A wall opened from the command line keeps its old title until
            // somebody names it; a saved wall is always called its name.
            self.wall = if self.saved.is_some() || name_changed {
                wall.named(
                    &self.settings.name,
                    &self.settings.key_prefix(),
                    &self.settings.label_prefix(),
                )
            } else {
                wall
            };
            if let Some(tiles) = &self.tiles {
                let _ = tiles.send(tiles::Change::Wall(self.wall.clone()));
            }
            if let Some(patcher) = &self.patcher {
                patcher.retitle(&self.wall.title());
            }
        }
        for field in ["interface", "page_port"] {
            if changed.iter().any(|f| f == field) && !self.restart_needed.iter().any(|f| f == field)
            {
                self.restart_needed.push(field.to_string());
            }
        }
        let mut problem = None;
        if changed.iter().any(|f| f == "open_at_login") {
            if let Err(e) = self.set_login_item() {
                problem = Some(e);
            }
        }
        self.save(&patch);
        self.refresh_menu();
        match problem {
            Some(problem) => Err(problem),
            None => Ok(()),
        }
    }

    /// Write the page's change into the file, over what the file says —
    /// never the running settings whole, which may carry this run's flags.
    fn save(&mut self, patch: &Value) {
        let Some(saved) = self.saved.as_mut() else {
            return;
        };
        if let Err(problem) = saved.on_disk.apply(patch, Unknown::Refuse) {
            lunalux_log::say!("lunalux-multiview: not saved: {problem}");
            return;
        }
        if let Err(problem) = saved.store.save(&saved.on_disk) {
            lunalux_log::say!("lunalux-multiview: not saved: {problem}");
        }
    }

    fn save_layout_text(&self, text: &Value) -> Result<String, String> {
        let text = text
            .as_str()
            .ok_or("`layout_text` is the layout file's text")?;
        Layout::parse(text).map_err(|e| format!("That layout does not read: {e}"))?;
        let path = match (&self.saved, self.settings.id.as_deref()) {
            (Some(saved), Some(id)) => saved.store.layout_path(id),
            _ => std::env::temp_dir().join(format!("lunalux-multiview-{}.lmv", std::process::id())),
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, text).map_err(|e| format!("writing {}: {e}", path.display()))?;
        // Saved walls name their own layout file relatively, so the walls
        // directory can be copied to another machine whole.
        Ok(match (&self.saved, path.file_name()) {
            (Some(_), Some(name)) => name.to_string_lossy().to_string(),
            _ => path.display().to_string(),
        })
    }

    /// The layout `settings` describe: the preset or file, with the tile
    /// names over it.
    fn layout_for(&self, settings: &WallSettings) -> Result<Layout, String> {
        let store = self.saved.as_ref().map(|saved| &saved.store);
        resolve_layout(
            &settings.layout,
            store,
            &settings.tile_names,
            &settings.tile_kinds,
        )
    }

    fn restart(&mut self) -> Result<(), String> {
        if self.restarting {
            return Ok(());
        }
        let Some(program) = self.context.reopen.first() else {
            return Err("this wall does not know how it was started".to_string());
        };
        let mut command = std::process::Command::new(program);
        command
            .args(&self.context.reopen[1..])
            .arg("--claim-wait")
            .arg("10");
        if let Some(parent) = self.context.watch_parent {
            command.arg("--watch-parent").arg(parent.to_string());
        }
        // The new process holds the termination signals itself, first thing
        // in its own `main` — releasing them here only returns it to the
        // ordinary, unheld state until it does (MV-24).
        lunalux_view::termination::release_held_signals(&mut command);
        command
            .spawn()
            .map_err(|e| format!("could not start the wall again: {e}"))?;
        self.restarting = true;
        // Let go of the wall's claim now, so the new process can take it
        // the moment this one is gone; and close the window, which ends
        // this process the ordinary way — tiles and outputs taken off the
        // node, not left for their leases.
        if let Some(saved) = self.saved.take() {
            drop(saved.lock);
            self.saved = Some(Saved {
                store: saved.store,
                on_disk: saved.on_disk,
                lock: WallLock::none(),
            });
        }
        if let Some(patcher) = &self.patcher {
            patcher.close();
        }
        Ok(())
    }

    // ------------------------------------------------------------ outputs

    fn output(&self, which: Which) -> &crate::saved::Output {
        match which {
            Which::Resend => &self.settings.resend,
            Which::Resend20 => &self.settings.resend20,
        }
    }

    fn output_mut(&mut self, which: Which) -> &mut crate::saved::Output {
        match which {
            Which::Resend => &mut self.settings.resend,
            Which::Resend20 => &mut self.settings.resend20,
        }
    }

    fn running(&self, which: Which) -> bool {
        match which {
            Which::Resend => self.resend.is_some(),
            Which::Resend20 => self.resend20.is_some(),
        }
    }

    fn transmitting(&self, which: Which) -> bool {
        match which {
            Which::Resend => self.resend.as_ref().is_some_and(Resend::enabled),
            Which::Resend20 => self.resend20.as_ref().is_some_and(ReSend20::enabled),
        }
    }

    /// The sinks the window composes into, one per running output.
    fn sinks(&self) -> Vec<Box<dyn WallSink>> {
        self.resend
            .as_ref()
            .map(Resend::sink)
            .into_iter()
            .chain(self.resend20.as_ref().map(ReSend20::sink))
            .collect()
    }

    /// Stop an output if it is running, and start it again as its settings
    /// now say if they say it is on.
    fn restart_output(&mut self, which: Which) -> Result<(), String> {
        self.problems.remove(which.field());
        self.stop_output(which);
        if self.output(which).enabled {
            self.start_output(which)?;
            if let Some(patcher) = &self.patcher {
                patcher.set_walls(self.sinks());
            }
        }
        Ok(())
    }

    /// Take an output down without a frame in flight into it: stop it
    /// wanting frames, hand the window the sinks without it, wait for the
    /// render thread to let go of it, and only then drop it.
    fn stop_output(&mut self, which: Which) {
        let old = match which {
            Which::Resend => self.resend.take().map(|old| {
                old.stop_frames();
                Retired::Resend(old)
            }),
            Which::Resend20 => self.resend20.take().map(|old| {
                old.stop_frames();
                Retired::Resend20(old)
            }),
        };
        let Some(old) = old else {
            return;
        };
        if let Some(patcher) = &self.patcher {
            patcher.set_walls(self.sinks());
            let until = Instant::now() + RELEASE_WAIT;
            while !old.released() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if old.released() || self.patcher.is_none() {
            drop(old);
        } else {
            // The render thread still has it — it is closing, or wedged.
            // Dropping it now could wait for ever on a frame that thread
            // will never hand back, so it is set aside instead.
            self.retired.push(old);
        }
    }

    fn start_output(&mut self, which: Which) -> Result<(), String> {
        if !OUTPUTS_AVAILABLE {
            return Err(OUTPUTS_UNAVAILABLE.to_string());
        }
        let output = self.output(which).clone();
        let labels = self.settings.labels && output.labels;
        let interface = self.output_interface(which);
        let destination = SocketAddrV4::new(output.group, output.port);
        let prefix = self.settings.key_prefix();
        // ADR 0035 decision 6: an interface below a jumbo MTU cannot carry
        // large packets, on either output (TR-10). LunaLux never changes
        // the MTU.
        if output.large_packets {
            if let Some(why) = large_packets_unavailable(interface.as_deref()) {
                return Err(why);
            }
        }
        match which {
            Which::Resend => {
                let resend = Resend::start(&ReSendOptions {
                    destination,
                    interface,
                    width: output.width,
                    height: output.height,
                    fps: output.fps_at(self.settings.rate),
                    bpp_x1000: (output.bpp * 1000.0).round() as u32,
                    codec_dir: self.context.codec_dir.clone(),
                    codec: output.codec.clone(),
                    key: format!("{prefix}{}", self.context.resend_key),
                    label: self.settings.resend_label(),
                    no_nmos: self.context.no_resend_nmos,
                    node_service_port: self.context.node_service_port,
                    start_enabled: !self.context.resend_idle,
                    labels,
                    large_packets: output.large_packets,
                })
                .map_err(|e| format!("The compressed output did not start: {e}"))?;
                self.resend = Some(resend);
            }
            Which::Resend20 => {
                let resend20 = ReSend20::start(&ReSend20Options {
                    destination,
                    interface,
                    width: output.width,
                    height: output.height,
                    fps: output.fps_at(self.settings.rate),
                    key: format!("{prefix}{}", self.context.resend20_key),
                    label: self.settings.resend20_label(),
                    no_nmos: self.context.no_resend20_nmos,
                    node_service_port: self.context.node_service_port,
                    start_enabled: !self.context.resend20_idle,
                    labels,
                    large_packets: output.large_packets,
                })
                .map_err(|e| format!("The uncompressed output did not start: {e}"))?;
                self.resend20 = Some(resend20);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ sound

    /// Put what is heard into effect (MV-11, MV-31): the mix's tiles
    /// summed on the speakers and into the sound output, every other tile
    /// silent, and the speaker mark on each one heard. The speakers open
    /// while anything is in the mix and close when nothing is.
    fn hear(&mut self) {
        match self.settings.mix.is_empty() {
            true => self.speakers = None,
            false if self.speakers.is_none() => self.speakers = Some(Speakers::start(48_000)),
            false => {}
        }
        let mut ears = self.ears.lock().unwrap_or_else(|p| p.into_inner());
        ears.mix = self.settings.mix.clone();
        ears.outlets = self
            .speakers
            .iter()
            .map(|speakers| Arc::clone(speakers.mix()))
            .chain(self.resend30.iter().map(|sound| Arc::clone(sound.mix())))
            .collect();
        tiles::listen(&self.chrome, &ears);
    }

    /// The names of the tiles in the mix that are in the layout, as their
    /// UMDs say them, in layout order.
    fn heard_tiles(&self) -> Vec<String> {
        self.wall
            .layout()
            .tiles()
            .iter()
            .filter(|tile| self.settings.mix.contains_key(tile.key()))
            .map(|tile| tile.label().to_string())
            .collect()
    }

    /// How many channels tile `key`'s sound has, while it has one.
    fn channels_of(&self, key: &str) -> Option<u16> {
        self.chrome.sound(key).map(|sound| sound.essence_channels())
    }

    /// When one tile is heard and it has a sound: its key, the pair its
    /// first mixed channel is in, and how many pairs it has — what the
    /// menu's *Channels* line steps through.
    fn lone_tile(&self) -> Option<(String, u32, u32)> {
        let mut tiles = self.settings.mix.iter();
        let (key, sides) = tiles.next()?;
        if tiles.next().is_some() {
            return None;
        }
        let pairs = u32::from(self.channels_of(key)?).div_ceil(2);
        let first = u32::from(*sides.keys().next()?);
        Some((key.clone(), (first - 1) / 2 % pairs.max(1), pairs))
    }

    fn start_sound(&mut self) -> Result<(), String> {
        let output = self.settings.resend30.clone();
        let interface = output
            .interface
            .clone()
            .or_else(|| self.settings.interface.clone())
            .or_else(|| self.context.machine_interface.clone());
        let sound = ReSend30::start(&ReSend30Options {
            destination: SocketAddrV4::new(output.group, output.port),
            interface,
            shape: output.shape,
            key: format!(
                "{}{}",
                self.settings.key_prefix(),
                self.context.resend30_key
            ),
            label: self.settings.resend30_label(),
            no_nmos: self.context.no_resend30_nmos,
            node_service_port: self.context.node_service_port,
            start_enabled: !self.context.resend30_idle,
            picture_sdp: self.resend20.as_ref().map(ReSend20::sdp),
        })
        .map_err(|e| format!("The sound output did not start: {e}"))?;
        self.resend30 = Some(sound);
        Ok(())
    }

    /// Stop the sound output if it runs, and start it again as its settings
    /// now say if they say it is on — and hear it either way. A sound
    /// output that will not start is said on the page, not a refusal: it
    /// goes last, after whatever else the change moved (its description is
    /// cut from the uncompressed picture's), and a picture change already
    /// made is not undone for it.
    fn restart_sound(&mut self) {
        self.problems.remove(SOUND);
        // Off the node and its socket closed before a new one takes the
        // same group and key.
        self.resend30 = None;
        if self.settings.resend30.enabled {
            if let Err(problem) = self.start_sound() {
                lunalux_log::say!("lunalux-multiview: {problem}");
                self.problems.insert(SOUND, problem);
            }
        }
        self.hear();
    }

    fn sound_status(&self) -> Value {
        let state = match &self.resend30 {
            Some(sound) if sound.enabled() => "sending",
            Some(_) => "stopped by a controller",
            None if self.problems.contains_key(SOUND) => "failed",
            None => "off",
        };
        let tap = self.resend30.as_ref().map(ReSend30::mix_stats);
        json!({
            "state": state,
            "problem": self.problems.get(SOUND),
            "destination": self.resend30.as_ref().map(|s| s.destination().to_string()),
            "shape": self.resend30.as_ref().map(|s| s.shape().as_str()),
            "clock": self.resend30.as_ref().map(|s| s.clock().to_string()),
            "packets_sent": self.resend30.as_ref().map(|s| s.stats().packets_queued),
            "paired_with_resend20": self.resend30.as_ref().map(ReSend30::paired),
            "carrying": Some(self.heard_tiles().join(", ")).filter(|words| !words.is_empty()),
            "buffered_ms": tap.map(|t| (t.buffered_ms * 10.0).round() / 10.0),
            "gaps": tap.map(|t| t.gaps),
            "refused_rate": tap.and_then(|t| t.refused_rate),
            "nmos": self.resend30.as_ref().and_then(ReSend30::nmos),
            "media": self.resend30.as_ref().map(|_| "audio/L24"),
            "sdp": self.resend30.as_ref().map(|_| "api/v1/wall/sdp/resend30"),
        })
    }

    // ------------------------------------------------------ login items

    fn set_login_item(&self) -> Result<(), String> {
        let Some(id) = self.settings.id.as_deref() else {
            return Ok(());
        };
        // MV-14: a headless wall is started by the engine, with the
        // machine; a login item would open it on a desktop it has not got.
        // One left from a desktop run stays until the wall next runs there.
        if self.context.headless {
            return Ok(());
        }
        crate::autostart::set(
            id,
            &self.settings.name,
            &self.context.reopen,
            self.settings.open_at_login,
        )
        .map(|_| ())
    }

    /// At start, make the login item match the setting: an app that moved
    /// or was updated leaves an item pointing at the old place.
    fn reconcile_login_item(&self) {
        if self.settings.id.is_none() {
            return;
        }
        if let Err(problem) = self.set_login_item() {
            lunalux_log::say!("lunalux-multiview: {problem}");
        }
    }

    // ------------------------------------------------------------ status

    /// What a controller's list calls a receiver of this wall labelled
    /// `label`: the machine, the wall, the tile (N-28).
    fn nmos_label(&self, label: &str) -> String {
        format!(
            "{}{}",
            self.context.machine_prefix,
            tiles::node_label(&self.settings.label_prefix(), label)
        )
    }

    fn describe(&self) -> Value {
        let tiles = self.board.lock().unwrap_or_else(|p| p.into_inner()).clone();
        // MV-31: what is heard as of this change, not the board's last
        // publication a moment ago.
        let mixed = self.chrome.mixed();
        let differs: Vec<String> = match &self.saved {
            Some(saved) => {
                let (running, on_disk) = (self.settings.to_json(), saved.on_disk.to_json());
                running
                    .as_object()
                    .map(|fields| {
                        fields
                            .keys()
                            .filter(|key| running.get(*key) != on_disk.get(*key))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            }
            None => Vec::new(),
        };
        let file = self.saved.as_ref().and_then(|saved| {
            self.settings
                .id
                .as_deref()
                .map(|id| saved.store.path(id).display().to_string())
        });
        json!({
            "wall": self.settings.to_json(),
            "saved": self.saved.is_some(),
            "file": file,
            "walls": self.saved.as_ref().map(|saved| saved.store.dir().display().to_string()),
            "config": self.context.config_path.display().to_string(),
            "this_run_differs_from_saved": differs,
            "restart_needed": self.restart_needed,
            "page": self.page_port.map(|port| json!({
                "port": port,
                "url": format!("http://127.0.0.1:{port}/"),
            })),
            "window": {
                "open": self.patcher.is_some(),
                // MV-14: no window at all; the wall is its outputs.
                "headless": self.context.headless,
                "fullscreen": self.chrome.fullscreen(),
                "title": self.wall.title(),
            },
            "tiles": tiles.iter().map(|tile| json!({
                "key": tile.key,
                "label": tile.label,
                // MV-32: a difference tile is not a receiver; its A and B
                // are, each with a name of its own.
                "nmos_label": tile.difference.is_none().then(|| self.nmos_label(&tile.label)),
                "difference": tile.difference.as_ref().map(|inputs| {
                    let input = |input: &tiles::Input, letter: &str| json!({
                        "nmos_label": self.nmos_label(&format!("{} · {letter}", tile.label)),
                        "source": input.source,
                        "address": input.address,
                        "routed": input.routed,
                        "packets": input.packets,
                        "lost": input.lost,
                        "damaged": input.damaged,
                    });
                    json!({ "a": input(&inputs[0], "A"), "b": input(&inputs[1], "B") })
                }),
                "source": tile.source,
                "address": tile.address,
                "routed": tile.routed,
                "packets": tile.packets,
                "lost": tile.lost,
                "damaged": tile.damaged,
                // MV-11: its sound, when it has one, and whether it is heard.
                "sound": (tile.sound_channels > 0).then(|| json!({
                    "channels": tile.sound_channels,
                    "packets": tile.sound_packets,
                    "lost": tile.sound_lost,
                })),
                "heard": mixed.contains_key(&tile.key),
            })).collect::<Vec<_>>(),
            "layout_text": self.wall.layout().to_text(),
            // MV-31: the speakers the mix plays on, or why there are none.
            "speakers": self.speakers.as_ref().map(|speakers| {
                let out = speakers.stats();
                json!({ "device": out.device, "problem": out.problem, "gaps": out.reprimes })
            }),
            "outputs": {
                "resend": self.output_status(Which::Resend),
                "resend20": self.output_status(Which::Resend20),
                "resend30": self.sound_status(),
            },
            "clock": crate::clock::describe(),
            "open_at_login_installed": self.settings.id.as_deref().is_some_and(crate::autostart::is_set),
            "choices": {
                "presets": Layout::preset_names(),
                "sizes": crate::saved::SIZES
                    .iter()
                    .map(|(w, h)| format!("{w}x{h}"))
                    .collect::<Vec<_>>(),
                "codecs": self.codecs,
                "interfaces": interface_names(),
                "outputs_available": OUTPUTS_AVAILABLE,
                "outputs_unavailable_because": (!OUTPUTS_AVAILABLE).then_some(OUTPUTS_UNAVAILABLE),
            },
            "version": lunalux_log::BUILD,
        })
    }

    fn output_status(&self, which: Which) -> Value {
        let state = if self.running(which) {
            if self.transmitting(which) {
                "sending"
            } else {
                "stopped by a controller"
            }
        } else if self.problems.contains_key(which.field()) {
            "failed"
        } else {
            "off"
        };
        let (destination, format, clock, frames, nmos) = match which {
            Which::Resend => match &self.resend {
                Some(r) => (
                    Some(r.destination().to_string()),
                    Some(r.format()),
                    Some(r.clock().to_string()),
                    Some(r.stats().frames_sent),
                    r.nmos(),
                ),
                None => (None, None, None, None, None),
            },
            Which::Resend20 => match &self.resend20 {
                Some(r) => (
                    Some(r.destination().to_string()),
                    Some(r.format()),
                    Some(r.clock().to_string()),
                    Some(r.stats().frames_sent),
                    r.nmos(),
                ),
                None => (None, None, None, None, None),
            },
        };
        json!({
            "state": state,
            "problem": self.problems.get(which.field()),
            "destination": destination,
            "size": format.map(|(w, h, _)| format!("{w}x{h}")),
            "fps": format.map(|(_, _, fps)| fps),
            "clock": clock,
            "frames_sent": frames,
            "nmos": nmos,
            "media": match which {
                Which::Resend => self.resend.as_ref().map(|r| format!("video/{}", r.media_subtype())),
                Which::Resend20 => self.resend20.as_ref().map(|_| "video/raw".to_string()),
            },
            "sdp": self.running(which).then(|| format!("api/v1/wall/sdp/{}", which.field())),
            // ADR 0035 decision 6: why this output's large packets are
            // greyed here — its interface below a jumbo MTU — or null.
            // Both outputs have them since TR-10.
            "large_packets_unavailable": large_packets_unavailable(self.output_interface(which).as_deref()),
        })
    }

    /// The interface an output leaves by: its own, the wall's, or the
    /// machine's — the same order [`Controller::start_output`] uses.
    fn output_interface(&self, which: Which) -> Option<String> {
        self.output(which)
            .interface
            .clone()
            .or_else(|| self.settings.interface.clone())
            .or_else(|| self.context.machine_interface.clone())
    }
}

/// Why an output leaving by `interface` cannot send large packets, when it
/// cannot (ADR 0035 decision 6): the interface's MTU is below a jumbo one.
/// `None` when it can, or when there is no interface or no MTU to read —
/// the sender then meets the wire as it is.
fn large_packets_unavailable(interface: Option<&str>) -> Option<String> {
    let mtu = lunalux_net::find_interface(interface?).ok().flatten()?.mtu;
    large_packets_unavailable_at(mtu)
}

/// [`large_packets_unavailable`] with the MTU already read: the sentence
/// Settings' pattern rows give, word for word.
fn large_packets_unavailable_at(mtu: Option<u32>) -> Option<String> {
    let mtu = mtu?;
    (mtu < lunalux_net::JUMBO_MTU).then(|| {
        format!(
            "This machine's network card is set to {mtu}.\nSet it to {} in the system's \
             network settings.",
            lunalux_net::JUMBO_MTU
        )
    })
}

/// What the menu says under *Half rate* (MV-20).
fn rate_detail(rate: Rate) -> &'static str {
    match rate {
        Rate::Full => "Every frame of every tile.",
        Rate::Half => "Every other frame. Cooler.",
    }
}

/// The settings an output is to have after a change.
fn next_output(next: &WallSettings, which: Which) -> &crate::saved::Output {
    match which {
        Which::Resend => &next.resend,
        Which::Resend20 => &next.resend20,
    }
}

/// The first sentence of a message, for a menu line with room for one.
fn first_sentence(text: &str) -> String {
    let end = text.find(". ").map_or(text.len(), |at| at + 1);
    let sentence = &text[..end];
    if sentence.chars().count() > 90 {
        let short: String = sentence.chars().take(88).collect();
        format!("{short}…")
    } else {
        sentence.to_string()
    }
}

/// A layout setting resolved: a preset by name, else a file (relative ones
/// inside the walls directory), with the saved tile names and kinds over
/// it.
pub fn resolve_layout(
    layout: &str,
    store: Option<&WallStore>,
    names: &BTreeMap<String, String>,
    kinds: &BTreeMap<String, TileKind>,
) -> Result<Layout, String> {
    let mut resolved = match Layout::preset(layout) {
        Some(preset) => preset,
        None => {
            let path = match store {
                Some(store) => store.resolve(layout),
                None => PathBuf::from(layout),
            };
            if !path.exists() && !layout.contains(['/', '.']) {
                return Err(format!(
                    "`{layout}` is not a layout preset and not a file. The presets are {}.",
                    Layout::preset_names().join(", ")
                ));
            }
            Layout::read(&path).map_err(|e| e.to_string())?
        }
    };
    for (key, name) in names {
        // A name for a tile this layout does not have is kept in the file
        // — the operator may switch back to a layout that does — and
        // simply has nothing to rename here.
        resolved.relabel(key, name);
    }
    dress_kinds(&mut resolved, kinds);
    Ok(resolved)
}

/// MV-32: the saved kinds over a layout — a tile made a difference tile
/// on the page, or one a file made one, made a picture again. A kind for
/// a tile this layout does not have is kept, as a name is.
pub fn dress_kinds(layout: &mut Layout, kinds: &BTreeMap<String, TileKind>) {
    for (key, kind) in kinds {
        layout.set_difference(key, *kind == TileKind::Difference);
    }
}

fn available_codecs(dir: Option<&std::path::Path>) -> Vec<String> {
    match lunalux_codec_host::CodecRegistry::load(dir) {
        Ok(registry) => registry
            .plugins()
            .iter()
            .map(|plugin| plugin.info().codec_id.clone())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn interface_names() -> Vec<String> {
    lunalux_net::list_interfaces()
        .map(|all| {
            all.into_iter()
                .filter(|iface| iface.flags.is_up && !iface.ipv4.is_empty())
                .map(|iface| iface.name)
                .collect()
        })
        .unwrap_or_default()
}

/// The window's half of the menu: reads what the control thread
/// published, and hands clicks back to it.
struct Menu {
    items: Arc<Mutex<Vec<MenuItem>>>,
    tx: Sender<Command>,
}

impl WallMenu for Menu {
    fn items(&self) -> Vec<MenuItem> {
        self.items.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn choose(&self, id: &str) {
        let _ = self.tx.send(Command::Menu(id.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR 0035 decision 6: the wall's output says what a pattern row
    /// says, word for word, on an interface below a jumbo MTU.
    #[test]
    fn large_packets_are_unavailable_below_a_jumbo_mtu() {
        assert_eq!(
            large_packets_unavailable_at(Some(1500)).as_deref(),
            Some(
                "This machine's network card is set to 1500.\nSet it to 9000 in the system's \
                 network settings."
            )
        );
        assert_eq!(large_packets_unavailable_at(Some(9000)), None);
        assert_eq!(large_packets_unavailable_at(None), None);
        assert_eq!(large_packets_unavailable(None), None);
    }

    #[test]
    fn a_menu_line_gets_the_first_sentence_of_a_problem() {
        assert_eq!(
            first_sentence("No codec was found. Loaded: nothing. A plugin is a dylib."),
            "No codec was found."
        );
        assert_eq!(first_sentence("Short"), "Short");
        let long = "x".repeat(200);
        assert!(first_sentence(&long).chars().count() <= 89);
    }

    #[test]
    fn saved_tile_names_rename_a_preset_and_survive_a_layout_without_them() {
        let mut names = BTreeMap::new();
        names.insert("1".to_string(), "Program".to_string());
        names.insert("9".to_string(), "Ninth".to_string());
        let quad = resolve_layout("2x2", None, &names, &BTreeMap::new()).expect("a preset");
        assert_eq!(quad.tiles()[0].label(), "Program");
        assert_eq!(quad.tiles()[1].label(), "Tile 2");
        let nine = resolve_layout("3x3", None, &names, &BTreeMap::new()).expect("a preset");
        assert_eq!(nine.tiles()[8].label(), "Ninth");
    }

    /// MV-32: a tile of a normal wall made a difference tile on the
    /// page, saved by key like its name, and the patch that does it.
    #[test]
    fn saved_tile_kinds_make_a_difference_tile_of_any_preset() {
        let mut wall = WallSettings::new(Some("1"));
        let changed = wall
            .apply(
                &json!({ "tile_kinds": { "4": "difference", "9": "difference" } }),
                Unknown::Refuse,
            )
            .expect("a kind is a setting");
        assert_eq!(changed, ["tile_kinds"]);
        let quad =
            resolve_layout("2x2", None, &wall.tile_names, &wall.tile_kinds).expect("a preset");
        assert!(quad.tiles()[3].is_difference());
        assert!(!quad.tiles()[0].is_difference());
        assert_eq!(quad.tiles()[3].label(), "Tile 4", "its name stays");
        let nine =
            resolve_layout("3x3", None, &wall.tile_names, &wall.tile_kinds).expect("a preset");
        assert!(
            nine.tiles()[8].is_difference(),
            "kept for a layout that has it"
        );
        assert_eq!(
            WallSettings::from_json("1", &wall.to_json())
                .expect("reads back")
                .tile_kinds,
            wall.tile_kinds
        );

        // And back to a picture; anything else is refused by name.
        wall.apply(
            &json!({ "tile_kinds": { "4": "picture" } }),
            Unknown::Refuse,
        )
        .expect("a picture again");
        let quad =
            resolve_layout("2x2", None, &wall.tile_names, &wall.tile_kinds).expect("a preset");
        assert!(!quad.tiles()[3].is_difference());
        let problem = wall
            .apply(&json!({ "tile_kinds": { "4": "grey" } }), Unknown::Refuse)
            .expect_err("not a kind");
        assert!(problem.contains("tile_kinds.4"), "{problem}");
    }

    #[test]
    fn a_layout_that_is_neither_preset_nor_file_is_named() {
        let problem =
            resolve_layout("2x3", None, &BTreeMap::new(), &BTreeMap::new()).expect_err("a typo");
        assert!(problem.contains("2x3"), "{problem}");
        assert!(problem.contains("2x2"), "{problem}");
    }
}
