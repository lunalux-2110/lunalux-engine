//! **LunaLux Viewer, the application** (V-06).
//!
//! The owner, at the bench on 2026-09-27: *"viewer is just multiviewer
//! with the feeds in multiple rearrangeable windows and no output."* So
//! this is the wall's shape (MV-10) with windows where the wall has tiles:
//!
//! - **One process, many windows** (MV-15's design, absorbed): one event
//!   loop ([`lunalux_view::app::run_desk`]), one engine and one capture tap
//!   for every stream every window shows — M4-14 measured three 1080p60
//!   streams in three processes at 85 % damaged frames, and in one at
//!   0.9 %. Each window is separately draggable, named, and routable.
//! - **Windows are the operator's.** Made, named, renamed and removed on
//!   Viewer's settings page (its API, `crate::page`) or with ⌘N, which
//!   asks for a name first — a deliberate act, not a side effect of a
//!   click. **Only a window that exists is on the network**: each open
//!   window is one video receiver and one audio receiver on this machine's
//!   node, through the node service, and nothing else is.
//! - **A rename keeps the route.** A window's NMOS key is its id
//!   (`window/<id>`), never its name, so renaming relabels the same
//!   receiver — same UUID, same route (the owner: *"they are trying to
//!   rename the patched instance of the window, not making a statement
//!   about its routing"*).
//! - **Windows and their routes come back.** Where each was, how big, and
//!   whether it was open are saved (`crate::saved`); the node remembers
//!   each key's route and restores it when the window registers again.
//! - **Nothing closes a window but the operator** (V-05's TV on the
//!   desk). Losing a stream is NO SIGNAL in the window. Closing one takes
//!   it off the network until it is opened again — unless it asked to
//!   "open when routed to", in which case it stays on the network and a
//!   route opens it. Closing the last one quits Viewer, which keeps every
//!   window as it was for next time.
//! - **Sound**: each window receives the sound routed to its audio
//!   receiver (audio follows video from Connections, N-10); one window at
//!   a time plays it on this machine's output, with a pair selector.
//!
//! Threads: the event loop (the main thread), this module's control
//! thread — which owns every window's patcher and the node client, and
//! is where anything slow happens — and the settings page's workers,
//! which only ask the control thread.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lunalux_node_service::{Build, Client, Counters};
use lunalux_view::app::{self, Desk, DeskEvent, DeskKey, Patcher, RunOptions};
use lunalux_view::chrome::{ChromeState, MenuItem, MenuKind, WallChrome, WallMenu};
use lunalux_view::layout::{Composition, Layout};
use lunalux_view::source::{RunningSources, SdpInput, SourceSpec};

use crate::saved::{self, Store, ViewerSettings, WindowSettings};

/// The name this app registers with the node service under. Part of every
/// window's identity — the service files a window's key under it — so it
/// never changes between releases. LunaLux's one-time move of its old
/// viewer slots (`lunalux-bench`'s `viewer_app.rs`) writes keys under it.
pub const APP: &str = "lunalux-viewer";

/// How often the control thread collects what controllers have asked for,
/// reports what each window is receiving, and notices changes made on a
/// window itself. The node service's long poll is what makes a route
/// prompt; this is only the cadence of collecting it (the wall's number).
const POLL: Duration = Duration::from_millis(250);

/// How many flows the one capture tap has room for: a picture and a sound
/// for thirty-two windows. Room is a count, not memory held.
const ROOM: usize = 64;

/// A window dragged or resized is saved this long after it settles, not on
/// every step of the drag.
const SAVE_AFTER: Duration = Duration::from_secs(1);

/// How long a refusal said on a window stays there.
const FLASH_FOR: Duration = Duration::from_secs(6);

/// What a window's audio receiver says it takes: AES67 / ST 2110-30's two
/// sample formats, as the OBS source's audio receiver does (N-10). All
/// `audio/…` is what makes the node call it an audio receiver.
const AUDIO_MEDIA_TYPES: [&str; 2] = ["audio/L24", "audio/L16"];

/// A window's picture receiver's key on the node.
pub fn video_key(id: &str) -> String {
    format!("window/{id}")
}

/// A window's sound receiver's key on the node.
pub fn audio_key(id: &str) -> String {
    format!("window/{id}/audio")
}

/// What a controller's list calls a window: `Viewer · Program`, which the
/// node service puts the machine's name in front of — `studio-mac · Viewer ·
/// Program` (N-28). The middle word says it is somewhere to look at video
/// (M6-08's shape); a window whose own name already says so — `Viewer 1`,
/// every new window's — is not told twice: `studio-mac · Viewer 1`.
fn label(name: &str) -> String {
    let says_viewer = name
        .get(..APP_WORD.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(APP_WORD))
        && name[APP_WORD.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
    if says_viewer {
        return name.to_string();
    }
    format!("{APP_WORD} · {name}")
}

/// The word a window's label is introduced by.
const APP_WORD: &str = "Viewer";

/// What Viewer is given to run with.
pub struct Options {
    /// The machine's settings file; Viewer's own sits beside it.
    pub config_path: PathBuf,
    pub iface: Option<String>,
    pub codec_dir: Option<PathBuf>,
    /// Where this machine's node service answers (its engine's page port).
    pub node_service_port: u16,
    /// The settings page's port, when the command line says; otherwise the
    /// saved one.
    pub page_port: Option<u16>,
    /// Register windows on the node. Off only for a test with no node.
    pub nmos: bool,
    /// This machine's results folder, where Viewer's words go when it has
    /// no terminal.
    pub results: PathBuf,
}

/// Run LunaLux Viewer until the operator quits it.
pub fn run(options: Options) -> Result<(), String> {
    // Before any thread starts, so every thread inherits the mask (R-43's
    // rule): a SIGTERM — a logout, `apt remove`, the uninstaller — is a
    // quit, with every window saved and its receivers off the node, not a
    // death a controller reads as a crash.
    lunalux_view::termination::hold_termination_signals();
    let store = Store::beside(&options.config_path);
    let Some(lock) = store.claim()? else {
        return bring_forward(&store, options.page_port);
    };
    let mut settings = store.load()?.unwrap_or_default();
    // Opening Viewer opens a window (V-05): the ones left open, or — the
    // very first time — Viewer 1, or the first of them if every one was
    // closed.
    if settings.windows.is_empty() {
        let name = settings.next_name();
        settings.create(&name)?;
    }
    if !settings.windows.iter().any(|window| window.open) {
        settings.windows[0].open = true;
    }
    store.save(&settings)?;

    let console = crate::console::to_results_when_detached(&options.results, "viewer");
    if let Some(path) = &console {
        lunalux_log::say!(
            "viewer-dev: LunaLux Viewer's words go to {}",
            path.display()
        );
    }
    lunalux_log::say!(
        "viewer-dev: LunaLux Viewer — {} {} (saved in {})",
        settings.windows.len(),
        if settings.windows.len() == 1 {
            "window"
        } else {
            "windows"
        },
        store.path().display()
    );
    if let Err(problem) = crate::autostart::set(settings.open_at_login) {
        lunalux_log::say!("viewer-dev: open at login — {problem}");
    }

    // One engine, one tap, for every window (MV-15): each window's streams
    // are a snapshot of this, and a window closing leaves its streams
    // rather than stopping the engine the others are using.
    let master = lunalux_view::source::start_growable(&[], ROOM, options.iface.as_deref())?;
    // With no interface to open it on there is no shared tap to join, and
    // each window receives on its own — which works, and is the M4-14
    // shape on a Mac, so it is said.
    let shared = master.patch(&[]).is_ok();
    if !shared {
        lunalux_log::say!(
            "viewer-dev: this machine has no network interface set in LunaLux Settings, so each \
             window receives on its own. Set one for one shared capture."
        );
    }
    if let Some(note) = master
        .streams()
        .iter()
        .find_map(|stream| stream.receiver()?.receive_path_note())
    {
        lunalux_log::say!("viewer-dev: {note}");
    }

    let client = options.nmos.then(|| {
        // Saying its build (N-18), for the engine's Machines page.
        Arc::new(Client::attach_as(
            APP,
            &std::process::id().to_string(),
            Build::of_library(lunalux_log::BUILD),
            options.node_service_port,
        ))
    });
    let media_types = lunalux_codec_host::decodable_media_types(options.codec_dir.as_deref());

    let (tx, rx) = mpsc::channel::<Command>();
    let page_wanted = options.page_port.unwrap_or(settings.page_port);
    let page_given = options.page_port.is_some();

    let control = Control {
        settings,
        store,
        desk: None,
        client,
        media_types,
        master,
        shared,
        iface: options.iface.clone(),
        codec_dir: options.codec_dir.clone(),
        live: BTreeMap::new(),
        routes: BTreeMap::new(),
        on_network: BTreeSet::new(),
        quitting: false,
        quit_asked: false,
        deferred: Vec::new(),
        save_due: None,
        page_port: None,
        presence: None,
        commands: tx.clone(),
    };
    let thread = std::thread::Builder::new()
        .name("lunalux-viewer-control".into())
        .spawn(move || control.run(rx))
        .map_err(|e| format!("starting Viewer's control thread: {e}"))?;
    lunalux_view::termination::quit_on_termination("viewer-dev", QUIT_WITHIN, {
        let commands = tx.clone();
        move || commands.send(Command::Quit).is_ok()
    });

    // The page is served once there is an event loop to open windows on,
    // not before: a machine that cannot show a window (no display) must
    // not answer as if it could. Held here so it goes first at the end.
    let page: Arc<Mutex<Option<crate::page::Page>>> = Arc::default();
    let outcome = app::run_desk(app::DeskOptions {
        app_id: Some(app::VIEWER_APP_ID.to_string()),
        on_start: {
            let tx = tx.clone();
            let page = Arc::clone(&page);
            Box::new(move |desk| {
                match crate::page::Page::serve(tx.clone(), page_wanted) {
                    Ok(served) => {
                        let _ = tx.send(Command::PageUp {
                            port: served.port(),
                            remember: !page_given,
                        });
                        if let Ok(mut slot) = page.lock() {
                            *slot = Some(served);
                        }
                    }
                    Err(problem) => {
                        lunalux_log::say!("viewer-dev: no settings page — {problem}");
                    }
                }
                let _ = tx.send(Command::Started(desk));
            })
        },
        on_event: {
            let tx = tx.clone();
            Box::new(move |event| {
                let _ = tx.send(Command::Desk(event));
            })
        },
    });

    // The page first, so nothing asks for a change while Viewer comes
    // down; then the control thread, which saves and hands back the node
    // client and the engine; the windows' receivers leave the node when
    // the client goes (their routes are kept for next time), and the
    // engine is stopped last.
    drop(page.lock().ok().and_then(|mut slot| slot.take()));
    let _ = tx.send(Command::Stop);
    if let Ok((client, master)) = thread.join() {
        drop(client);
        master.shutdown();
    }
    drop(lock);
    outcome
}

/// Viewer is already running: ask it to come to the front — a second
/// click on its icon (V-06: "just bringing the app forward is fine").
fn bring_forward(store: &Store, port: Option<u16>) -> Result<(), String> {
    let port = port.unwrap_or_else(|| {
        store
            .load()
            .ok()
            .flatten()
            .map_or(saved::DEFAULT_PAGE_PORT, |settings| settings.page_port)
    });
    crate::report::request(port, "POST", "/api/v1/viewer/raise", "{}")
        .map(|_| {
            lunalux_log::say!("viewer-dev: LunaLux Viewer is already open; it is in front now")
        })
        .map_err(|problem| {
            format!(
                "LunaLux Viewer is already running, and its page does not answer on port {port} \
                 ({problem})"
            )
        })
}

/// Something for the control thread.
pub enum Command {
    /// The event loop is running, and this is how windows are opened on it.
    Started(Desk),
    /// The settings page is being served on `port`. `remember` writes it
    /// down when it is not the one asked for, so LunaLux's "Viewer
    /// settings" link finds it.
    PageUp { port: u16, remember: bool },
    /// Something happened to a window.
    Desk(DeskEvent),
    /// The settings page (or anything else speaking its API) is asking.
    Page(Request, Sender<Result<Value, String>>),
    /// A line of a window's menu was chosen.
    Menu { window: String, item: String },
    /// ⌘N in a window, and the name typed for the new one.
    NewWindow { from: String, name: String },
    /// A window was renamed from inside it (the `N` key).
    Rename { window: String, name: String },
    /// Quit, as the menu's Quit does but without asking: a termination
    /// signal, or `POST /api/v1/viewer/quit`.
    Quit,
    /// Viewer is quitting: save, and hand back the node and the engine.
    Stop,
}

/// What the page asks. See `crate::page` for the routes.
pub enum Request {
    Describe,
    Viewer(Value),
    Create(Value),
    Window(String, Value),
    Remove(String),
    Raise,
    Quit,
}

/// What the network has routed to one window, open or not.
#[derive(Debug, Clone, Default, PartialEq)]
struct Route {
    /// The picture: its description, and what the network calls its
    /// sender (MV-18: the UMD reads `BMD Unit A · SDI 1` like a wall's).
    video: Option<(String, Option<String>)>,
    /// The sound: its description.
    audio: Option<String>,
}

/// What a window was last given, so an unchanged answer changes nothing.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    spec: Option<SourceSpec>,
    sound: Option<String>,
    name: String,
}

/// A window that is open on the desk.
struct Live {
    key: DeskKey,
    patcher: Patcher,
    chrome: Arc<ChromeState>,
    /// When the window's own switches last changed, so a change made on
    /// the window is saved.
    generation: u64,
    menu: Arc<Mutex<MenuState>>,
    shown: Option<Shown>,
    /// Why what was routed here cannot be shown, when it cannot.
    problem: Option<String>,
    /// A refusal to say on the window for a moment.
    flash: Option<(String, Instant)>,
    /// What the window's notes say now, so they are sent only on change.
    notes: Vec<String>,
}

/// What a window's menu shows, kept current by the control thread and read
/// by the window thread (cheaply, as `WallMenu::items` must be).
#[derive(Debug, Clone, Default)]
struct MenuState {
    sound_here: bool,
    pairs: u32,
    pair: u32,
    open_on_route: bool,
    has_page: bool,
    /// V-07: every window Viewer has — its id, its name, and whether it is
    /// open — for the menu bar's *Window* menu and the menu's *Windows*.
    windows: Vec<(String, String, bool)>,
}

/// What a window line's id starts with: `window:` and the window's id.
const WINDOW_LINE: &str = "window:";

/// One window's menu: Viewer's lines, between the window's own switches
/// and Quit.
struct Menu {
    window: String,
    state: Arc<Mutex<MenuState>>,
    commands: Sender<Command>,
}

impl WallMenu for Menu {
    fn items(&self) -> Vec<MenuItem> {
        let state = self
            .state
            .lock()
            .map(|state| state.clone())
            .unwrap_or_default();
        let item = |id: &str, label: &str, detail: Option<String>, kind| MenuItem {
            id: id.to_string(),
            label: label.to_string(),
            detail,
            kind,
        };
        let mut items = Vec::new();
        if state.has_page {
            items.push(item(
                "settings",
                "Settings…",
                Some("Make, name and remove windows".to_string()),
                MenuKind::Settings,
            ));
        }
        items.push(item("new", "New Window…", None, MenuKind::NewWindow));
        items.push(item(
            "sound",
            "Sound from this window",
            Some("One window at a time plays".to_string()),
            MenuKind::Toggle(state.sound_here),
        ));
        if state.sound_here && state.pairs > 1 {
            items.push(item(
                "pair",
                &format!("Channels {}", pair_name(state.pair)),
                Some("Next pair".to_string()),
                MenuKind::Action,
            ));
        }
        items.push(item(
            "open_on_route",
            "Open when routed to",
            Some("Stays on the network while closed".to_string()),
            MenuKind::Toggle(state.open_on_route),
        ));
        // V-07: every window, open or closed. Closing this one is the
        // menu's own *Close Window* (⌘W), which every desk window has.
        for (id, name, open) in &state.windows {
            items.push(item(
                &format!("{WINDOW_LINE}{id}"),
                name,
                None,
                MenuKind::Window {
                    open: *open,
                    this: *id == self.window,
                },
            ));
        }
        items
    }

    fn choose(&self, id: &str) {
        let _ = self.commands.send(Command::Menu {
            window: self.window.clone(),
            item: id.to_string(),
        });
    }

    fn named(&self, _id: &str, name: String) {
        let _ = self.commands.send(Command::NewWindow {
            from: self.window.clone(),
            name,
        });
    }
}

/// `1–2` for pair 0.
fn pair_name(pair: u32) -> String {
    format!("{}–{}", pair * 2 + 1, pair * 2 + 2)
}

/// A window's picture area: one tile, named for the window, so its UMD,
/// NO SIGNAL and debug block are the wall's own (a window is a one-tile
/// wall).
fn composition(name: &str, streams: usize) -> Composition {
    let mut layout = Layout::grid(1);
    layout.relabel("1", name);
    Composition::in_order(layout, streams)
}

/// Everything Viewer is, owned by one thread.
struct Control {
    settings: ViewerSettings,
    store: Store,
    desk: Option<Desk>,
    client: Option<Arc<Client>>,
    media_types: Vec<String>,
    /// The engine every window's streams are snapshots of.
    master: RunningSources,
    /// Whether `master` has a shared tap to join. Without one — no
    /// interface set — each window's streams are an engine of their own.
    shared: bool,
    iface: Option<String>,
    codec_dir: Option<PathBuf>,
    /// The windows open on the desk, by id.
    live: BTreeMap<String, Live>,
    /// What the network has routed to each window on it.
    routes: BTreeMap<String, Route>,
    /// The windows whose receivers are on the node.
    on_network: BTreeSet<String>,
    quitting: bool,
    /// A quit asked for before the event loop was running.
    quit_asked: bool,
    /// The page's questions that arrived before the event loop was
    /// running, answered once the windows are opening — so the first
    /// answer a client gets already has them.
    deferred: Vec<(Request, Sender<Result<Value, String>>)>,
    save_due: Option<Instant>,
    page_port: Option<u16>,
    /// The node service's last word on whether this machine can be routed
    /// to at all.
    presence: Option<String>,
    commands: Sender<Command>,
}

impl Control {
    fn run(mut self, commands: Receiver<Command>) -> (Option<Arc<Client>>, RunningSources) {
        let mut next_poll = Instant::now();
        loop {
            let wait = next_poll.saturating_duration_since(Instant::now());
            match commands.recv_timeout(wait) {
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= next_poll {
                next_poll = Instant::now() + POLL;
                self.poll_network();
                self.notice_windows();
                self.refresh_notes();
            }
            if self.save_due.is_some_and(|due| Instant::now() >= due) {
                self.save();
            }
        }
        self.save();
        (self.client.take(), self.master.clone())
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Started(desk) => {
                if self.quit_asked {
                    desk.quit();
                    return;
                }
                self.desk = Some(desk);
                let open: Vec<String> = self
                    .settings
                    .windows
                    .iter()
                    .filter(|window| window.open)
                    .map(|window| window.id.clone())
                    .collect();
                for id in open {
                    self.open(&id);
                }
                // Windows closed with "open when routed to" are on the
                // network too, waiting for a route.
                let waiting: Vec<String> = self
                    .settings
                    .windows
                    .iter()
                    .filter(|window| !window.open && window.open_on_route)
                    .map(|window| window.id.clone())
                    .collect();
                for id in waiting {
                    self.register(&id);
                }
                for (request, reply) in std::mem::take(&mut self.deferred) {
                    let answer = self.request(request);
                    let _ = reply.send(answer);
                }
            }
            Command::PageUp { port, remember } => {
                self.page_port = Some(port);
                if remember && port != self.settings.page_port {
                    self.settings.page_port = port;
                    self.save();
                }
                self.refresh_menus();
            }
            Command::Desk(event) => self.desk_event(event),
            Command::Page(request, reply) if self.desk.is_none() && !self.quit_asked => {
                self.deferred.push((request, reply));
            }
            Command::Page(request, reply) => {
                let answer = self.request(request);
                let _ = reply.send(answer);
            }
            Command::Menu { window, item } => self.menu(&window, &item),
            Command::NewWindow { from, name } => {
                if let Err(problem) = self.create(&name) {
                    self.flash(&from, problem);
                }
            }
            Command::Rename { window, name } => {
                if let Err(problem) = self.rename(&window, &name) {
                    self.flash(&window, problem);
                }
            }
            Command::Quit => self.quit(),
            Command::Stop => {}
        }
    }

    /// Close every window and end Viewer, keeping each window as it was.
    fn quit(&mut self) {
        match self.desk.as_ref() {
            Some(desk) => {
                desk.quit();
            }
            None => self.quit_asked = true,
        }
    }

    // ------------------------------------------------------------ windows

    /// Open window `id` on the desk — or bring it forward if it is open.
    fn open(&mut self, id: &str) {
        if let Some(live) = self.live.get(id) {
            live.patcher.window().raise();
            return;
        }
        let (Some(desk), Some(window)) = (self.desk.as_ref(), self.settings.window(id).cloned())
        else {
            return;
        };
        let empty = match self.empty() {
            Ok(empty) => empty,
            Err(problem) => {
                lunalux_log::say!("viewer-dev: {}: {problem}", window.name);
                return;
            }
        };
        let chrome = Arc::new(ChromeState::new(
            window.labels,
            window.stats,
            window.fullscreen,
        ));
        let menu = Arc::new(Mutex::new(MenuState::default()));
        // A new window with nowhere of its own opens a step down and right
        // of the last one, rather than exactly over it.
        let position = window.position.or_else(|| self.cascade());
        let rename = {
            let commands = self.commands.clone();
            let id = id.to_string();
            Box::new(move |name: String| {
                let _ = commands.send(Command::Rename {
                    window: id.clone(),
                    name,
                });
            }) as Box<dyn Fn(String) + Send>
        };
        let options = RunOptions {
            title: Some(window.name.clone()),
            composition: Some(composition(&window.name, 0)),
            fullscreen: window.fullscreen,
            position,
            size: window.size,
            app_id: Some(app::VIEWER_APP_ID.to_string()),
            who: app::WindowIdentity {
                identity: None,
                iface: self.iface.clone(),
            },
            rename: Some(rename),
            wall: Some(WallChrome {
                state: Arc::clone(&chrome),
                menu: Box::new(Menu {
                    window: id.to_string(),
                    state: Arc::clone(&menu),
                    commands: self.commands.clone(),
                }),
            }),
            ..Default::default()
        };
        let Some(patcher) = desk.open(empty, options) else {
            return;
        };
        lunalux_log::say!("viewer-dev: {} is open", window.name);
        self.live.insert(
            id.to_string(),
            Live {
                key: patcher.key(),
                patcher,
                generation: chrome.generation(),
                chrome,
                menu,
                shown: None,
                problem: None,
                flash: None,
                notes: Vec::new(),
            },
        );
        self.register(id);
        self.show(id, true);
        self.refresh_menus();
    }

    /// A set of no streams for a window to start from: a snapshot of the
    /// shared engine, or an engine of its own when there is none to share.
    fn empty(&self) -> Result<RunningSources, String> {
        match self.shared {
            true => self.master.patch(&[]),
            false => lunalux_view::source::start(&[]),
        }
    }

    /// Where a window with no remembered place opens: a step from the last
    /// window that has one.
    fn cascade(&self) -> Option<(i32, i32)> {
        self.settings
            .windows
            .iter()
            .rev()
            .filter(|window| self.live.contains_key(&window.id))
            .find_map(|window| window.position)
            .map(|(x, y)| (x + 32, y + 32))
    }

    /// Close window `id`: off the desk, and off the network unless it
    /// opens when routed to. The last open window is Viewer itself, so
    /// closing it quits.
    fn close(&mut self, id: &str) {
        let Some(live) = self.live.get(id) else {
            return;
        };
        if self.open_count() <= 1 {
            if let Some(desk) = self.desk.as_ref() {
                desk.quit();
            }
            return;
        }
        live.patcher.window().close();
    }

    /// How many windows are open and staying open — not ones already on
    /// their way off the desk.
    fn open_count(&self) -> usize {
        self.live
            .keys()
            .filter(|id| self.settings.window(id).is_some_and(|window| window.open))
            .count()
    }

    /// A new window called `name`, opened now.
    fn create(&mut self, name: &str) -> Result<String, String> {
        let id = self.settings.create(name)?.id.clone();
        lunalux_log::say!("viewer-dev: made a window called {}", name.trim());
        self.save();
        self.open(&id);
        Ok(id)
    }

    /// Rename window `id` — its title, its UMD, and its label on the
    /// network. Its key stays, so its route does.
    fn rename(&mut self, id: &str, name: &str) -> Result<(), String> {
        self.settings.rename(id, name)?;
        self.save();
        let name = self.settings.window(id).map(|w| w.name.clone());
        if let (Some(live), Some(name)) = (self.live.get(id), name.as_ref()) {
            live.patcher.retitle(name);
        }
        if self.on_network.contains(id) {
            self.register(id);
        }
        self.show(id, false);
        self.refresh_menus();
        Ok(())
    }

    /// Remove window `id` for good: off the desk, off the network, and its
    /// route forgotten.
    fn remove(&mut self, id: &str) -> Result<(), String> {
        if self.settings.window(id).is_none() {
            return Err(format!("There is no window {id}."));
        }
        let staying = self.live.contains_key(id)
            && self.settings.window(id).is_some_and(|window| window.open);
        if staying && self.open_count() == 1 {
            return Err(
                "That is the only open window. Open or make another first — or quit Viewer."
                    .to_string(),
            );
        }
        let removed = self.settings.remove(id);
        if let Some(live) = self.live.get(id) {
            live.patcher.window().close();
        }
        self.unregister(id, true);
        self.routes.remove(id);
        self.save();
        if let Some(window) = removed {
            lunalux_log::say!("viewer-dev: removed {}", window.name);
        }
        self.refresh_menus();
        Ok(())
    }

    /// What window `id` should be showing, given to it — only what
    /// changed. `force` gives it again whatever it was showing.
    fn show(&mut self, id: &str, force: bool) {
        let Some(window) = self.settings.window(id).cloned() else {
            return;
        };
        let route = self.routes.get(id).cloned().unwrap_or_default();
        let audible = self.settings.sound.as_deref() == Some(id);
        let iface = self.iface.clone();
        let codec_dir = self.codec_dir.clone();
        let Some(live) = self.live.get_mut(id) else {
            return;
        };

        // The picture: what a controller routed here wins over what the
        // operator gave the window by hand, which is shown whenever
        // nothing is routed (both doors permanent, as on the wall).
        //
        // Described by the window's id, not its name: the description is
        // part of the stream's spec, and a spec that changed is a stream
        // joined again — a rename must not blink the picture.
        let spec = match (&route.video, &window.sdp) {
            (Some((sdp, sender)), _) => Some(live_spec(
                format!("the stream routed to window {id}"),
                sdp.clone(),
                sender.clone(),
                iface.clone(),
                codec_dir,
            )),
            (None, Some(sdp)) => Some(live_spec(
                format!("the stream given to window {id} by hand"),
                sdp.clone(),
                None,
                iface.clone(),
                codec_dir,
            )),
            (None, None) => None,
        };
        // The sound: what was routed to the window's audio receiver, or
        // the picture's own `m=audio` when its description has one.
        let sound = route.audio.clone().or_else(|| match &spec {
            Some(SourceSpec::Live { sdp: Some(sdp), .. }) if sdp.text.contains("m=audio") => {
                Some(sdp.text.clone())
            }
            _ => None,
        });
        let wanted = Shown {
            spec: spec.clone(),
            sound: sound.clone(),
            name: window.name.clone(),
        };
        let showing = live.patcher.showing();
        if !force && live.shown.as_ref() == Some(&wanted) {
            if let Some(audio) = showing.audio() {
                audio.set_audible(audible);
                audio.set_pair(window.pair);
            }
            return;
        }

        let mut problem = None;
        let specs: Vec<SourceSpec> = spec.into_iter().collect();
        // Joined to the shared engine; or, with none to share, an engine
        // of the window's own, which the window shuts down once it has
        // swapped to it (V-05's way).
        let joined = match self.shared {
            true => showing.patch(&specs),
            false => lunalux_view::source::start(&specs),
        };
        let next = match joined {
            Ok(next) => next,
            Err(why) => {
                lunalux_log::say!("viewer-dev: {}: {why}", window.name);
                problem = Some(why);
                match self.shared {
                    true => showing.patch(&[]),
                    false => lunalux_view::source::start(&[]),
                }
                .unwrap_or_else(|_| (*showing).clone())
            }
        };
        let next = match next.with_sound(sound.as_deref(), audible, iface.as_deref()) {
            Ok(next) => next,
            Err(why) => {
                if route.audio.is_some() {
                    lunalux_log::say!("viewer-dev: {}: {why}", window.name);
                    problem.get_or_insert(why);
                }
                next.with_sound(None, false, iface.as_deref())
                    .unwrap_or_else(|_| next.clone())
            }
        };
        if let Some(audio) = next.audio() {
            audio.set_pair(window.pair);
        }
        for stream in next.streams() {
            lunalux_log::say!("viewer-dev: {}: {}", window.name, stream.description());
        }
        let streams = next.len();
        live.patcher.patch(next, composition(&window.name, streams));
        live.shown = Some(wanted);
        live.problem = problem;
        self.refresh_notes();
        self.refresh_menus();
    }

    // ------------------------------------------------------------ the network

    /// Put window `id`'s receivers on the node — or re-advertise them,
    /// which is how a rename reaches a controller: same key, same UUID,
    /// new label.
    fn register(&mut self, id: &str) {
        let (Some(client), Some(window)) = (self.client.as_ref(), self.settings.window(id)) else {
            return;
        };
        let accepted: Vec<&str> = self.media_types.iter().map(String::as_str).collect();
        // The descriptions are the window's name and `<name>/Audio`: what
        // Bench's audio-follow pairs a picture and its sound by (a device's
        // channel name with its essence suffix), so a route to the picture
        // brings the sound with it.
        client.register_receiver_accepting(
            &video_key(id),
            &label(&window.name),
            &window.name,
            self.iface.as_deref(),
            &accepted,
        );
        client.register_receiver_accepting(
            &audio_key(id),
            &format!("{}/Audio", label(&window.name)),
            &format!("{}/Audio", window.name),
            self.iface.as_deref(),
            &AUDIO_MEDIA_TYPES,
        );
        self.on_network.insert(id.to_string());
    }

    /// Take window `id`'s receivers off the node: put away, with the route
    /// remembered for when it comes back — or, for a removed window,
    /// forgotten.
    fn unregister(&mut self, id: &str, forget: bool) {
        if !self.on_network.remove(id) {
            return;
        }
        let Some(client) = self.client.as_ref() else {
            return;
        };
        for key in [video_key(id), audio_key(id)] {
            if forget {
                client.remove(&key);
            } else {
                client.leave(&key);
            }
        }
        // What was routed is the node's to say again when the window comes
        // back, not this thread's to remember stale.
        self.routes.remove(id);
    }

    /// What controllers have asked of every window on the network, and
    /// what each is receiving, reported back.
    fn poll_network(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        for id in self.on_network.clone() {
            let mut changed = false;
            let mut opened_by_route = false;
            if let Some(change) = client.take_change(&video_key(&id)) {
                let route = self.routes.entry(id.clone()).or_default();
                let before = route.video.clone();
                match (change.receiving, change.sdp) {
                    (true, Some(sdp)) => {
                        route.video = Some((sdp, change.sender_name));
                        opened_by_route = true;
                    }
                    (true, None) => {
                        // Transport parameters with no description: enough
                        // to join a group, not to decode a picture.
                        lunalux_log::say!(
                            "viewer-dev: window {id} was routed with no stream description, so \
                             there is nothing to show"
                        );
                        client.receiver_closed(&video_key(&id));
                    }
                    (false, _) => {
                        route.video = None;
                        client.receiver_closed(&video_key(&id));
                    }
                }
                changed |= route.video != before;
            }
            if let Some(change) = client.take_change(&audio_key(&id)) {
                let route = self.routes.entry(id.clone()).or_default();
                let before = route.audio.clone();
                match (change.receiving, change.sdp) {
                    (true, Some(sdp)) => route.audio = Some(sdp),
                    (true, None) | (false, _) => {
                        route.audio = None;
                        client.receiver_closed(&audio_key(&id));
                    }
                }
                changed |= route.audio != before;
            }
            if !changed {
                continue;
            }
            if self.live.contains_key(&id) {
                self.show(&id, false);
            } else if opened_by_route
                && self
                    .settings
                    .window(&id)
                    .is_some_and(|window| window.open_on_route)
            {
                // The controller's convenience, asked for per window: a
                // route opens it (V-05's, now opt-in).
                if let Some(window) = self.settings.window_mut(&id) {
                    window.open = true;
                }
                self.save();
                self.open(&id);
            }
        }

        // What each window is receiving, for the node to report (N-13): a
        // window patched to a live sender that delivers nothing is no
        // signal, not "receiving".
        for id in self.on_network.clone() {
            let showing = self.live.get(&id).map(|live| live.patcher.showing());
            let video = showing.as_ref().and_then(|showing| {
                showing
                    .streams()
                    .first()
                    .map(|s| crate::report::counters(s))
            });
            client.receiver_counters(&video_key(&id), video);
            let audio = showing
                .as_ref()
                .and_then(|showing| showing.audio().map(|audio| audio.snapshot().session))
                .map(|session| Counters {
                    payload_bytes: session.rx.bytes,
                    packets: session.rx.packets,
                    frames: session.packets_delivered,
                    packets_lost: session.packets_lost,
                    frames_damaged: 0,
                    raster_mismatch: None,
                    two_senders: None,
                    picture: None,
                });
            client.receiver_counters(&audio_key(&id), audio);
        }

        let presence = client.presence();
        let note = (!presence.attached)
            .then(|| presence.note.lines().next().map(str::to_string))
            .flatten();
        if note != self.presence {
            self.presence = note;
        }
    }

    // ------------------------------------------------------------ what windows say

    /// A change made on a window itself — labels, debug stats, fullscreen
    /// from its menu or its keys — saved like one made on the page.
    fn notice_windows(&mut self) {
        let mut changed = false;
        for (id, live) in self.live.iter_mut() {
            let generation = live.chrome.generation();
            if generation == live.generation {
                continue;
            }
            live.generation = generation;
            if let Some(window) = self.settings.window_mut(id) {
                window.labels = live.chrome.labels();
                window.stats = live.chrome.stats();
                window.fullscreen = live.chrome.fullscreen();
                changed = true;
            }
        }
        if changed {
            self.save_soon();
        }
    }

    /// Each window's notes: the few things an operator looking at it needs
    /// to be told — that nothing can be routed here yet, what could not be
    /// shown, a refusal just made.
    fn refresh_notes(&mut self) {
        let now = Instant::now();
        for live in self.live.values_mut() {
            let mut notes = Vec::new();
            if let Some(presence) = &self.presence {
                notes.push(presence.clone());
            }
            if let Some(problem) = &live.problem {
                notes.push(format!("Cannot show what was routed here: {problem}"));
            }
            if let Some((flash, until)) = &live.flash {
                if now < *until {
                    notes.push(flash.clone());
                } else {
                    live.flash = None;
                }
            }
            if notes != live.notes {
                live.notes = notes.clone();
                live.patcher.set_notes(notes);
            }
        }
    }

    fn flash(&mut self, id: &str, words: String) {
        if let Some(live) = self.live.get_mut(id) {
            live.flash = Some((words, Instant::now() + FLASH_FOR));
        }
        self.refresh_notes();
    }

    /// Every window's menu lines, as they now stand.
    fn refresh_menus(&mut self) {
        let windows: Vec<(String, String, bool)> = self
            .settings
            .windows
            .iter()
            .map(|window| {
                let open = window.open && self.live.contains_key(&window.id);
                (window.id.clone(), window.name.clone(), open)
            })
            .collect();
        for (id, live) in &self.live {
            let Some(window) = self.settings.window(id) else {
                continue;
            };
            let channels = live
                .patcher
                .showing()
                .audio()
                .map_or(0, |audio| audio.essence_channels());
            if let Ok(mut state) = live.menu.lock() {
                *state = MenuState {
                    sound_here: self.settings.sound.as_deref() == Some(id.as_str()),
                    pairs: u32::from(channels).div_ceil(2),
                    pair: window.pair,
                    open_on_route: window.open_on_route,
                    has_page: self.page_port.is_some(),
                    windows: windows.clone(),
                };
            }
        }
    }

    /// One window at a time on this machine's output (V-06): this one, or
    /// none. Only the device changes hands; every window keeps receiving.
    fn set_sound(&mut self, id: Option<String>) {
        self.settings.sound = id;
        for (id, live) in &self.live {
            if let Some(audio) = live.patcher.showing().audio() {
                audio.set_audible(self.settings.sound.as_deref() == Some(id.as_str()));
            }
        }
        self.refresh_menus();
        self.save();
    }

    // ------------------------------------------------------------ menus and the desk

    fn menu(&mut self, id: &str, item: &str) {
        match item {
            "settings" => self.open_page(),
            "sound" => {
                let on = self.settings.sound.as_deref() == Some(id);
                self.set_sound((!on).then(|| id.to_string()));
            }
            "pair" => {
                let pairs = self.live.get(id).map_or(1, |live| {
                    live.menu.lock().map_or(1, |state| state.pairs.max(1))
                });
                if let Some(window) = self.settings.window_mut(id) {
                    window.pair = (window.pair + 1) % pairs;
                }
                self.show(id, false);
                self.refresh_menus();
                self.save();
            }
            "open_on_route" => {
                let Some(window) = self.settings.window_mut(id) else {
                    return;
                };
                window.open_on_route = !window.open_on_route;
                self.refresh_menus();
                self.save();
            }
            // V-07: a window chosen in the menu bar's *Window* menu (or the
            // menu's *Windows*): open it if it is closed, bring it forward
            // if it is open.
            other => {
                let Some(target) = other.strip_prefix(WINDOW_LINE) else {
                    return;
                };
                if !self.live.contains_key(target) {
                    let Some(window) = self.settings.window_mut(target) else {
                        return;
                    };
                    window.open = true;
                    self.save();
                }
                self.open(target);
                self.refresh_menus();
            }
        }
    }

    /// The settings page, in this machine's browser.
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
            lunalux_log::say!("viewer-dev: could not open {url} ({opener}: {e})");
        }
    }

    fn desk_event(&mut self, event: DeskEvent) {
        match event {
            DeskEvent::Closed(key) => {
                let Some(id) = self.id_of(key) else {
                    return;
                };
                self.live.remove(&id);
                if self.quitting {
                    return;
                }
                let waits = match self.settings.window_mut(&id) {
                    Some(window) => {
                        window.open = false;
                        lunalux_log::say!("viewer-dev: {} was closed", window.name);
                        window.open_on_route
                    }
                    // Removed on the page: already off the network.
                    None => return,
                };
                if !waits {
                    self.unregister(&id, false);
                }
                self.save();
                self.refresh_menus();
            }
            DeskEvent::Moved { window, x, y } => {
                if let Some(id) = self.id_of(window) {
                    if let Some(window) = self.settings.window_mut(&id) {
                        window.position = Some((x, y));
                        self.save_soon();
                    }
                }
            }
            DeskEvent::Resized {
                window,
                width,
                height,
            } => {
                if let Some(id) = self.id_of(window) {
                    if let Some(window) = self.settings.window_mut(&id) {
                        window.size = Some((width, height));
                        self.save_soon();
                    }
                }
            }
            DeskEvent::Failed { window, error } => {
                if let Some(id) = self.id_of(window) {
                    self.live.remove(&id);
                    if let Some(window) = self.settings.window_mut(&id) {
                        window.open = false;
                        lunalux_log::say!("viewer-dev: {} could not open: {error}", window.name);
                    }
                    self.unregister(&id, false);
                    self.save();
                }
            }
            DeskEvent::Quitting => {
                self.quitting = true;
                self.save();
            }
        }
    }

    fn id_of(&self, key: DeskKey) -> Option<String> {
        self.live
            .iter()
            .find(|(_, live)| live.key == key)
            .map(|(id, _)| id.clone())
    }

    // ------------------------------------------------------------ the page's API

    fn request(&mut self, request: Request) -> Result<Value, String> {
        match request {
            Request::Describe => {}
            Request::Viewer(patch) => {
                let next = saved::apply_viewer(&self.settings, &patch)?;
                if next.open_at_login != self.settings.open_at_login {
                    crate::autostart::set(next.open_at_login)?;
                }
                let sound = next.sound.clone();
                let sound_changed = sound != self.settings.sound;
                self.settings.open_at_login = next.open_at_login;
                self.settings.page_port = next.page_port;
                if sound_changed {
                    self.set_sound(sound);
                }
                self.save();
            }
            Request::Create(new) => {
                let name = match new.get("name") {
                    Some(Value::String(name)) => name.clone(),
                    Some(_) => return Err("A name is text.".to_string()),
                    None => self.settings.next_name(),
                };
                self.create(&name)?;
            }
            Request::Window(id, patch) => self.change_window(&id, &patch)?,
            Request::Remove(id) => self.remove(&id)?,
            Request::Quit => {
                let answer = self.describe();
                self.quit();
                return Ok(answer);
            }
            Request::Raise => {
                if self.live.is_empty() {
                    if let Some(first) = self.settings.windows.first().map(|w| w.id.clone()) {
                        self.open(&first);
                    }
                }
                for live in self.live.values() {
                    live.patcher.window().raise();
                }
            }
        }
        Ok(self.describe())
    }

    /// A window's settings changed from the page, carried out: whatever
    /// changed, and nothing else.
    fn change_window(&mut self, id: &str, patch: &Value) -> Result<(), String> {
        let before = self
            .settings
            .window(id)
            .cloned()
            .ok_or_else(|| format!("There is no window {id}."))?;
        let next = saved::apply_window(&self.settings, id, patch)?;
        if next.name != before.name {
            self.rename(id, &next.name)?;
        }
        let window = self.settings.window_mut(id).expect("checked above");
        let WindowSettings {
            fullscreen,
            labels,
            stats,
            open_on_route,
            pair,
            sdp,
            open,
            ..
        } = next;
        window.fullscreen = fullscreen;
        window.labels = labels;
        window.stats = stats;
        window.open_on_route = open_on_route;
        window.pair = pair;
        window.sdp = sdp.clone();
        if let Some(live) = self.live.get(id) {
            live.chrome.set_labels(labels);
            live.chrome.set_stats(stats);
            if fullscreen != before.fullscreen {
                live.patcher.window().set_fullscreen(fullscreen);
            }
        }
        match (open, self.live.contains_key(id)) {
            (true, false) => {
                if let Some(window) = self.settings.window_mut(id) {
                    window.open = true;
                }
                self.open(id);
            }
            (false, true) => {
                // Closed from now on — unless it is the last one, whose
                // close is Viewer quitting, which keeps it for next time.
                if self.open_count() > 1 {
                    self.close(id);
                    if let Some(window) = self.settings.window_mut(id) {
                        window.open = false;
                    }
                } else {
                    self.close(id);
                }
            }
            _ => {}
        }
        if !self.live.contains_key(id) {
            // Closed: on the network only if it opens when routed to.
            match open_on_route {
                true => self.register(id),
                false if !open => self.unregister(id, false),
                false => {}
            }
        }
        if sdp != before.sdp || pair != before.pair {
            self.show(id, false);
        }
        self.refresh_menus();
        self.save();
        Ok(())
    }

    /// Viewer as the API answers it: what is saved, and what each window is
    /// doing now.
    fn describe(&self) -> Value {
        let mut value = self.settings.to_json();
        value["name"] = json!("LunaLux Viewer");
        value["page_port"] = json!(self.page_port.unwrap_or(self.settings.page_port));
        value["network"] = match &self.client {
            None => json!("Viewer was started with the network off."),
            Some(client) => json!(client.presence().note.replace('\n', " · ")),
        };
        if let Some(windows) = value["windows"].as_array_mut() {
            for window in windows {
                let id = window["id"].as_str().unwrap_or_default().to_string();
                window["state"] = self.window_state(&id);
            }
        }
        value
    }

    /// What a controller lists window `name` as: the machine first, the
    /// way the node service registers it (N-28) — or the window's own
    /// label while there is no node to say what the machine is called.
    fn network_name(&self, name: &str) -> String {
        let label = label(name);
        match self.client.as_ref().and_then(|c| c.presence().node_label) {
            Some(machine) => format!("{machine} · {label}"),
            None => label,
        }
    }

    fn window_state(&self, id: &str) -> Value {
        let route = self.routes.get(id);
        let live = self.live.get(id);
        let showing = live.map(|live| live.patcher.showing());
        let stream = showing.as_ref().and_then(|s| s.streams().first().cloned());
        let picture = stream.as_ref().map(|stream| {
            let stats = stream.stats();
            json!({
                "source": lunalux_view::labels::source_name(stream.spec()),
                "address": lunalux_view::labels::source_address(stream.spec()),
                "routed": route.is_some_and(|route| route.video.is_some()),
                "description": stream.description(),
                "packets": stats.packets_placed,
                "lost": stats.packets_lost,
                "frames": stats.frames_completed + stats.frames_damaged,
                "damaged": stats.frames_damaged,
            })
        });
        let audio = showing
            .as_ref()
            .and_then(|showing| showing.audio().cloned());
        let name = self
            .settings
            .window(id)
            .map(|window| window.name.clone())
            .unwrap_or_default();
        // Open means on the desk and staying there: a window the operator
        // has just closed reads closed while it is still going.
        let staying = self.settings.window(id).is_some_and(|window| window.open);
        json!({
            "open": live.is_some() && staying,
            "on_network": self.on_network.contains(id),
            "label": self.network_name(&name),
            "picture": picture,
            "sound": {
                "routed": route.is_some_and(|route| route.audio.is_some()),
                "receiving": audio.is_some(),
                "playing": audio.as_ref().is_some_and(|audio| audio.audible()),
                "pairs": audio.as_ref().map_or(0, |audio| u32::from(audio.essence_channels()).div_ceil(2)),
            },
            "problem": live.and_then(|live| live.problem.clone()),
        })
    }

    // ------------------------------------------------------------ saving

    fn save(&mut self) {
        self.save_due = None;
        if let Err(problem) = self.store.save(&self.settings) {
            lunalux_log::say!("viewer-dev: {problem}");
        }
    }

    fn save_soon(&mut self) {
        if self.save_due.is_none() {
            self.save_due = Some(Instant::now() + SAVE_AFTER);
        }
    }
}

/// How long a termination signal waits for Viewer's own quit before
/// ending the process anyway.
const QUIT_WITHIN: Duration = Duration::from_secs(10);

/// A live stream from a description, on Viewer's interface.
fn live_spec(
    what: String,
    text: String,
    name: Option<String>,
    iface: Option<String>,
    codec_dir: Option<PathBuf>,
) -> SourceSpec {
    SourceSpec::Live {
        sdp: Some(SdpInput { what, text, name }),
        addr: None,
        port: None,
        width: None,
        height: None,
        payload_type: None,
        iface,
        codec_dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window's identity on the network is its id, and its name is only
    /// a label — which is what makes a rename keep its route.
    #[test]
    fn a_window_is_keyed_by_id_and_labelled_by_name() {
        assert_eq!(video_key("3"), "window/3");
        assert_eq!(audio_key("3"), "window/3/audio");
        assert_eq!(label("Program"), "Viewer · Program");
        assert_eq!(label("Viewer 1"), "Viewer 1", "said once");
        assert_eq!(label("viewer left"), "viewer left");
        assert_eq!(label("Viewers"), "Viewer · Viewers");
    }

    /// A window is a one-tile wall named for the window, so its UMD says
    /// the window's name over what is routed to it.
    #[test]
    fn a_windows_picture_is_one_tile_named_for_it() {
        let composition = composition("Program", 1);
        let tiles = composition.layout().tiles();
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].label(), "Program");
        assert_eq!(tiles[0].key(), "1");
    }

    #[test]
    fn pairs_are_named_as_an_operator_counts_channels() {
        assert_eq!(pair_name(0), "1–2");
        assert_eq!(pair_name(3), "7–8");
    }

    /// The menu offers a new window (⌘N) and settings (⌘,), sound here,
    /// and a pair only when this window is the one playing and there is
    /// more than one pair.
    #[test]
    fn the_menu_says_what_this_window_can_do() {
        let (commands, heard) = mpsc::channel();
        let state = Arc::new(Mutex::new(MenuState {
            has_page: true,
            ..Default::default()
        }));
        let menu = Menu {
            window: "2".into(),
            state: Arc::clone(&state),
            commands,
        };
        let kinds: Vec<(String, MenuKind)> =
            menu.items().into_iter().map(|i| (i.id, i.kind)).collect();
        assert!(kinds.contains(&("settings".into(), MenuKind::Settings)));
        assert!(kinds.contains(&("new".into(), MenuKind::NewWindow)));
        assert!(kinds.contains(&("sound".into(), MenuKind::Toggle(false))));
        assert!(!kinds.iter().any(|(id, _)| id == "pair"));
        *state.lock().unwrap() = MenuState {
            sound_here: true,
            pairs: 4,
            pair: 1,
            has_page: true,
            ..Default::default()
        };
        let pair = menu.items().into_iter().find(|i| i.id == "pair").unwrap();
        assert_eq!(pair.label, "Channels 3–4");
        // V-07: every window, this one marked, the closed ones too.
        state.lock().unwrap().windows = vec![
            ("1".into(), "Program".into(), true),
            ("2".into(), "Wide".into(), true),
            ("3".into(), "Raichu".into(), false),
        ];
        let windows: Vec<(String, String, MenuKind)> = menu
            .items()
            .into_iter()
            .filter(|i| matches!(i.kind, MenuKind::Window { .. }))
            .map(|i| (i.id, i.label, i.kind))
            .collect();
        assert_eq!(
            windows,
            vec![
                (
                    "window:1".into(),
                    "Program".into(),
                    MenuKind::Window {
                        open: true,
                        this: false
                    }
                ),
                (
                    "window:2".into(),
                    "Wide".into(),
                    MenuKind::Window {
                        open: true,
                        this: true
                    }
                ),
                (
                    "window:3".into(),
                    "Raichu".into(),
                    MenuKind::Window {
                        open: false,
                        this: false
                    }
                ),
            ]
        );
        assert!(
            !menu.items().iter().any(|i| i.id == "close"),
            "closing is the menu's own Close Window (⌘W)"
        );
        menu.named("new", "Preview".into());
        match heard.try_recv() {
            Ok(Command::NewWindow { from, name }) => {
                assert_eq!((from, name), ("2".into(), "Preview".into()))
            }
            _ => panic!("the typed name goes to the control thread"),
        }
    }
}
