//! MV-10: what a multiviewer window does that a viewer window does not —
//! a menu, a pointer that gets out of the way, and a quit that asks first.
//! MV-17: a menu the operator can find — a MENU button, and the Mac's own
//! menu bar.
//!
//! The owner's bench notes of 2026-09-26 and 2026-09-27 are the
//! specification, and each piece here answers one of them:
//!
//! - *"It should have a menu that can be shown and hidden with a keyboard
//!   hotkey"* — F1, or the MENU button, opens [`draw_menu`]'s panel:
//!   labels, debug stats, the wall's outputs, fullscreen, settings, quit.
//! - *"a button with a gear and the text MENU appear whenever the mouse is
//!   moving towards the upper left corner … only … within the first 30
//!   seconds of the program opening and whenever the mouse is in the upper
//!   left 150 pixels"* (MV-17, replacing MV-10's hot corner, which fought
//!   macOS's own menu bar for the same pixels) — [`menu_button_shown`].
//!   Clicking it opens and closes the menu. **The menu stays open while
//!   its switches are used** (V-07: *"clicking the checkbox … causes the
//!   menu to hide and I have to reopen it … very clunky"*); Esc, a click
//!   outside it, the button, or a command that takes the operator
//!   somewhere else (settings, a new window, quit) closes it.
//! - *"⌘, did nothing … should have a shortcut to take us to settings"* —
//!   ⌘, (Ctrl+, off macOS) is the Mac's Settings key, so it opens the
//!   tool's settings ([`MenuKind::Settings`]); on a Mac the menu bar
//!   carries it too ([`bar_menus`]).
//! - *"Fullscreening the multiviewer should hide the mouse when it's not
//!   moving"* — [`CURSOR_HIDES_AFTER`].
//! - *"F11 is an unacceptable choice … (CMD F is typical?)"* (V-07) —
//!   fullscreen is ⌘F on a Mac (macOS's own ⌃⌘F and the green button
//!   still work) and Super+F elsewhere, in every LunaLux window
//!   ([`fullscreen_key`]); F11 stays off macOS only, where it is the
//!   desktop's own.
//! - *"I couldn't figure out how to get the mv out of full screen. I hit
//!   escape, I think it quit."* — on a wall, Escape leaves fullscreen and
//!   never quits; ⌘Q (Ctrl+Q) quits, and asks first while tiles are
//!   showing pictures, and so do the window's close button and the Dock's
//!   Quit.
//! - *"overlayed debug stats on/off (source multicast address, broken
//!   packets)"* — [`TileMeters`] and [`debug_lines`], one small block per
//!   tile.
//!
//! # Who owns what
//!
//! The window thread owns the menu's visibility, the pointer and the quit
//! prompt: they are about this window, and nothing outside it needs them.
//! The **settings** the menu flips — labels, debug stats, fullscreen — are
//! the tool's as well, because the tool saves them and serves them on its
//! settings page. They live in [`ChromeState`], a few atomics both sides
//! read without a lock, with a generation counter the tool watches to know
//! when the window changed one. The tool's own menu lines (its outputs,
//! its settings page) come through [`WallMenu`], which the window asks for
//! only while a menu is open or the menu bar is due a refresh, and whose
//! `choose` must return at once: this is the thread that owes the mouse an
//! answer (V-02).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::source::{RunningSource, SourceSpec};

/// How long the pointer has to be still, over a fullscreen wall, before
/// it hides. The owner's number is "when it's not moving"; two seconds is
/// long enough not to vanish under a hand that is still deciding where to
/// click, and short enough that a wall on a monitor across the room does
/// not wear a cursor for long.
pub const CURSOR_HIDES_AFTER: Duration = Duration::from_secs(2);

/// How long the MENU button shows after the window opens, wherever the
/// pointer is: the owner's "within the first 30 seconds of the program
/// opening", so an operator who has just launched the wall sees where its
/// menu lives.
pub const MENU_BUTTON_AT_START: Duration = Duration::from_secs(30);

/// How long a pointer resting on the MENU button keeps it, once it has
/// stopped moving (V-07). Long enough to read the button and decide; not
/// for ever, because a pointer parked there — or one the window last saw
/// there before it lost track of it — kept the button on the picture
/// until something moved (the owner, bench day 3: *"on first open the
/// menu button stays indefinitely"*).
pub(crate) const MENU_BUTTON_REST: Duration = Duration::from_secs(10);

/// How near the window's top-left corner, in points each way, brings the
/// MENU button back: the owner's "upper left 150 pixels x and y or so".
pub(crate) const MENU_BUTTON_ZONE: f64 = 150.0;

/// Where the MENU button sits, in points from the window's top-left.
const MENU_BUTTON_AT: [f32; 2] = [10.0, 10.0];

/// The gap between the MENU button and the menu it opens, in points.
const MENU_BELOW_BUTTON: f32 = 6.0;

/// The debug overlay's window: lost and damaged counts are "in the last
/// ten seconds" because a running total on a wall that has been up all
/// week says nothing about whether the picture is broken *now*.
pub const STATS_WINDOW: Duration = Duration::from_secs(10);

/// How often a tile's counters are sampled for [`STATS_WINDOW`]. Twenty
/// samples a window is plenty for a figure an operator reads, and the
/// sampling is a handful of atomic loads.
const SAMPLE_EVERY: Duration = Duration::from_millis(500);

/// A difference tile's gain until the operator picks another (MV-12): ×4,
/// the middle of the three. At ×1 a difference of a few codes of 1023 is
/// under one step of the 8-bit screen and a good codec looks perfectly
/// flat; ×4 makes a few codes a few steps.
pub const DEFAULT_DIFFERENCE_GAIN: u32 = 4;

/// The settings the wall's menu flips, shared between the window and the
/// tool that saves them.
///
/// Each is written by whichever side the operator used — the menu in the
/// window, or the settings page the tool serves — and read by both. Every
/// change bumps [`generation`](Self::generation), which is how the tool
/// learns the window changed one without being called back on the window
/// thread.
#[derive(Debug, Default)]
pub struct ChromeState {
    labels: AtomicBool,
    /// The UMD's two lines, each switchable (MV-18).
    umd_name: AtomicBool,
    umd_address: AtomicBool,
    stats: AtomicBool,
    fullscreen: AtomicBool,
    /// The wall's rate (MV-20): every tile keeps one frame in two, and
    /// the window draws half as often.
    half_rate: AtomicBool,
    /// MV-12: what a difference tile multiplies `a − b` by, and whether
    /// it reads a PSNR in its corner.
    difference_gain: AtomicU32,
    difference_psnr: AtomicBool,
    /// MV-11: whether a click on a tile, or its number, chooses the tile
    /// whose sound is heard — on for a tool that monitors its tiles, which
    /// then hears the choice through [`WallMenu::choose`].
    monitoring: AtomicBool,
    /// MV-31: the tiles whose sound is in the wall's mix, by key, each
    /// with which of its channels are (bit 0 is channel 1) — the tiles
    /// whose UMDs carry the speaker mark, and the channels whose meters are
    /// marked. Written by the tool, which decides.
    mixed: Mutex<BTreeMap<String, u64>>,
    /// MV-11: each tile's sound, by key, for its meter.
    sounds: Mutex<BTreeMap<String, Arc<crate::audio::AudioMonitor>>>,
    /// V-07: where the window is and how big, as it last reported.
    place: Mutex<Option<WindowPlace>>,
    generation: AtomicU64,
}

/// Where a window is on the desktop and how big (V-07), in logical points:
/// what a tool saves so the window opens there again
/// ([`RunOptions::position`](crate::app::RunOptions::position) and
/// [`RunOptions::size`](crate::app::RunOptions::size)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowPlace {
    /// The window's top-left corner. `None` where the window system will
    /// not say — Wayland tells no client where its window is, and lets
    /// none put it anywhere.
    pub position: Option<(i32, i32)>,
    /// Inside the frame.
    pub size: (u32, u32),
}

/// What [`WallMenu::choose`] hears when a click or a number key chooses a
/// tile's sound (MV-11): this, then the tile's key.
pub const MONITOR_CHOICE: &str = "monitor:";

/// What it hears for the number key that silences every tile (`0`).
pub const MONITOR_NONE: &str = "monitor-none";

impl ChromeState {
    /// Settings as the wall was saved.
    pub fn new(labels: bool, stats: bool, fullscreen: bool) -> Self {
        Self {
            labels: AtomicBool::new(labels),
            umd_name: AtomicBool::new(true),
            umd_address: AtomicBool::new(true),
            stats: AtomicBool::new(stats),
            fullscreen: AtomicBool::new(fullscreen),
            half_rate: AtomicBool::new(false),
            difference_gain: AtomicU32::new(DEFAULT_DIFFERENCE_GAIN),
            difference_psnr: AtomicBool::new(true),
            monitoring: AtomicBool::new(false),
            mixed: Mutex::new(BTreeMap::new()),
            sounds: Mutex::new(BTreeMap::new()),
            place: Mutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    /// MV-11: let a click on a tile, or its number, choose its sound.
    pub fn set_monitoring(&self, on: bool) {
        self.monitoring.store(on, Ordering::Relaxed);
    }

    pub fn monitoring(&self) -> bool {
        self.monitoring.load(Ordering::Relaxed)
    }

    /// MV-31: the tiles in the wall's mix, by key, with which of each
    /// one's channels are mixed (bit 0 is channel 1). Empty when nothing
    /// is heard.
    pub fn mixed(&self) -> BTreeMap<String, u64> {
        self.mixed
            .lock()
            .map(|mixed| mixed.clone())
            .unwrap_or_default()
    }

    pub fn set_mixed(&self, mixed: BTreeMap<String, u64>) {
        if let Ok(mut slot) = self.mixed.lock() {
            *slot = mixed;
        }
    }

    /// MV-11: every tile's sound, by key, replacing what was there.
    pub fn set_sounds(&self, sounds: BTreeMap<String, Arc<crate::audio::AudioMonitor>>) {
        if let Ok(mut slot) = self.sounds.lock() {
            *slot = sounds;
        }
    }

    /// MV-11: tile `key`'s sound, when it has one.
    pub fn sound(&self, key: &str) -> Option<Arc<crate::audio::AudioMonitor>> {
        self.sounds.lock().ok()?.get(key).cloned()
    }

    /// MV-11: every tile's sound, by key.
    pub fn sounds(&self) -> BTreeMap<String, Arc<crate::audio::AudioMonitor>> {
        self.sounds
            .lock()
            .map(|sounds| sounds.clone())
            .unwrap_or_default()
    }

    /// Whether each tile's name is drawn over it (its UMD).
    pub fn labels(&self) -> bool {
        self.labels.load(Ordering::Relaxed)
    }

    /// Which of a UMD's lines are drawn, when [`Self::labels`] are on —
    /// on the window and burnt into the wire alike.
    pub fn umd_lines(&self) -> crate::labels::UmdLines {
        crate::labels::UmdLines {
            name: self.umd_name.load(Ordering::Relaxed),
            address: self.umd_address.load(Ordering::Relaxed),
        }
    }

    /// Whether each tile carries the debug block: where its stream comes
    /// from, what it lost and damaged lately, what decoding it costs.
    pub fn stats(&self) -> bool {
        self.stats.load(Ordering::Relaxed)
    }

    /// Whether the window is fullscreen, as the window last reported it.
    /// Written by the window only: asking for a change is
    /// [`Patcher::set_fullscreen`](crate::app::Patcher::set_fullscreen),
    /// because only the window thread may touch the window.
    pub fn fullscreen(&self) -> bool {
        self.fullscreen.load(Ordering::Relaxed)
    }

    pub fn set_labels(&self, on: bool) {
        Self::set(&self.labels, on, &self.generation);
    }

    pub fn set_umd_lines(&self, lines: crate::labels::UmdLines) {
        Self::set(&self.umd_name, lines.name, &self.generation);
        Self::set(&self.umd_address, lines.address, &self.generation);
    }

    pub fn set_stats(&self, on: bool) {
        Self::set(&self.stats, on, &self.generation);
    }

    /// Whether the wall runs at half rate (MV-20): each tile processes
    /// every other frame of its stream, and the window draws half as often.
    pub fn half_rate(&self) -> bool {
        self.half_rate.load(Ordering::Relaxed)
    }

    /// Set by the tool, which owns what the rate also changes (the
    /// outputs' default fps); the render thread follows it on its next
    /// pass.
    pub fn set_half_rate(&self, on: bool) {
        Self::set(&self.half_rate, on, &self.generation);
    }

    /// One frame kept in this many: what [`Self::half_rate`] means to a
    /// session.
    pub fn frame_stride(&self) -> u32 {
        if self.half_rate() {
            2
        } else {
            1
        }
    }

    /// MV-12: a difference tile's gain: ×1, ×4 or ×16.
    pub fn difference_gain(&self) -> u32 {
        match self.difference_gain.load(Ordering::Relaxed) {
            0 => DEFAULT_DIFFERENCE_GAIN,
            gain => gain,
        }
    }

    /// Anything but 1, 4 or 16 is ignored.
    pub fn set_difference_gain(&self, gain: u32) {
        if crate::difference::GAINS.contains(&gain)
            && self.difference_gain.swap(gain, Ordering::Relaxed) != gain
        {
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    /// MV-12: whether a difference tile reads its PSNR in the corner.
    pub fn difference_psnr(&self) -> bool {
        self.difference_psnr.load(Ordering::Relaxed)
    }

    pub fn set_difference_psnr(&self, on: bool) {
        Self::set(&self.difference_psnr, on, &self.generation);
    }

    /// Where the window is and how big, as the window last reported — only
    /// while it is not fullscreen, which is the monitor's size, not the
    /// window's (V-07). Not counted in [`Self::generation`]: a drag reports
    /// many places a second, and a tool that saves them waits for the
    /// window to settle rather than writing each one.
    pub fn place(&self) -> Option<WindowPlace> {
        self.place.lock().ok().and_then(|place| *place)
    }

    pub(crate) fn set_place(&self, place: WindowPlace) {
        if let Ok(mut slot) = self.place.lock() {
            *slot = Some(place);
        }
    }

    /// The window's report of what it now is.
    pub(crate) fn set_fullscreen(&self, on: bool) {
        Self::set(&self.fullscreen, on, &self.generation);
    }

    /// Bumped on every change, from either side. A watcher that saw `n`
    /// and now sees something else has a setting to save.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn set(flag: &AtomicBool, on: bool, generation: &AtomicU64) {
        if flag.swap(on, Ordering::Relaxed) != on {
            generation.fetch_add(1, Ordering::Release);
        }
    }
}

/// One line of the wall's menu that the tool supplies.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuItem {
    /// What [`WallMenu::choose`] is handed when this is clicked.
    pub id: String,
    pub label: String,
    /// A short second line: where an output is going, why it is off.
    pub detail: Option<String>,
    pub kind: MenuKind,
}

/// What a menu line does when it is clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    /// A switch, drawn with its current state.
    Toggle(bool),
    /// A command.
    Action,
    /// The tool's settings (MV-17): a command, and the one ⌘, (Ctrl+, off
    /// macOS) and the Mac menu bar's *Settings…* choose. A tool offers at
    /// most one; a second is drawn in the window's menu and otherwise
    /// ignored.
    Settings,
    /// A new window (V-06): a command, and the one ⌘N (Ctrl+N off macOS)
    /// chooses. Choosing it opens a name field in the window first — a new
    /// window is a deliberate act that asks for its name — and the name
    /// goes to [`WallMenu::named`], not [`WallMenu::choose`].
    NewWindow,
    /// Shown, greyed, and not clickable: the detail line says why.
    Unavailable,
    /// One of the tool's windows (V-07: *"I wish I had a way to manage the
    /// viewer windows from the menubar menu"*). Listed in the Mac menu
    /// bar's *Window* menu and under *Windows* in the window's own menu;
    /// choosing it hands its id to [`WallMenu::choose`], and the tool
    /// opens it if it is closed or brings it forward if it is open.
    /// `this` marks the window whose menu it is — the one in front, when
    /// the menu bar asks.
    Window { open: bool, this: bool },
}

/// The tool's half of the wall's menu.
pub trait WallMenu: Send {
    /// The tool's lines, between the window's own switches and Quit. Asked
    /// for on every overlay pass while the menu is open, so it should be
    /// cheap: reading a few flags, not asking a device.
    fn items(&self) -> Vec<MenuItem>;

    /// The operator clicked `id`. Called on the window thread, so it must
    /// hand the work to a thread of the tool's and return at once (V-02).
    fn choose(&self, id: &str);

    /// The operator chose the [`MenuKind::NewWindow`] line `id` and typed
    /// `name` for the window (V-06). On the window thread, like
    /// [`WallMenu::choose`]. A tool with no such line never hears this.
    fn named(&self, id: &str, name: String) {
        let _ = (id, name);
    }
}

/// Everything a window needs to behave as an operator's wall (MV-10).
///
/// `None` in [`RunOptions::wall`](crate::app::RunOptions::wall) is every
/// window before MV-10, and a `viewer-dev` window still: Escape quits, `q`
/// quits, there is no menu.
pub struct WallChrome {
    pub state: Arc<ChromeState>,
    pub menu: Box<dyn WallMenu>,
}

/// The window's own menu lines, which need the window to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowItem {
    Labels,
    Stats,
    Fullscreen,
    /// Show or hide the window's menu — the MENU button, F1, and the Mac
    /// menu bar's *Show Menu*.
    Menu,
    /// Close this window of a desk (V-07: ⌘W, *Close Window*), which asks
    /// first when it is the last one and pictures are up — the desk's
    /// rule for its close button (V-06).
    Close,
    /// MV-12: a difference tile's gain: ×1, ×4 or ×16.
    DifferenceGain(u32),
    /// MV-12: a difference tile's PSNR readout, on or off.
    DifferencePsnr,
    /// Quit, asking first if there are pictures on the wall.
    Quit,
    /// Quit, already asked.
    QuitNow,
}

/// What a click in a menu asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MenuChoice {
    Window(WindowItem),
    Tool(String),
}

/// The wall's window-thread state.
pub(crate) struct WallUi {
    pub chrome: WallChrome,
    /// Whether the window's menu is open.
    pub menu: bool,
    /// When the window opened, for [`MENU_BUTTON_AT_START`].
    pub opened_at: Instant,
    /// Where the MENU button and the menu were drawn last, in points: a
    /// pointer resting on the button keeps it (and itself) visible, and a
    /// click outside both closes the menu.
    pub button_rect: Option<egui::Rect>,
    pub menu_rect: Option<egui::Rect>,
    pub confirm_quit: bool,
    /// When the pointer last moved over the window.
    pub last_moved: Instant,
    pub cursor_hidden: bool,
    /// Where the pointer is, in points, when it is over the window.
    pub pointer: Option<(f64, f64)>,
    pub meters: TileMeters,
    /// What the window's own menu clicks and keys asked for, carried out
    /// in `about_to_wait` where the event loop is to hand.
    pub pending: Vec<MenuChoice>,
}

impl WallUi {
    pub fn new(chrome: WallChrome) -> Self {
        let now = Instant::now();
        Self {
            chrome,
            menu: false,
            opened_at: now,
            button_rect: None,
            menu_rect: None,
            confirm_quit: false,
            last_moved: now,
            cursor_hidden: false,
            pointer: None,
            meters: TileMeters::default(),
            pending: Vec::new(),
        }
    }

    /// Whether the pointer is resting on the MENU button.
    pub fn over_button(&self) -> bool {
        match (self.button_rect, self.pointer) {
            (Some(rect), Some((x, y))) => rect.contains(egui::pos2(x as f32, y as f32)),
            _ => false,
        }
    }

    /// Whether anything is on screen that the pointer has to stay visible
    /// for.
    pub fn needs_pointer(&self) -> bool {
        self.menu || self.confirm_quit || self.over_button()
    }

    /// Whether the MENU button is drawn now.
    pub fn button_shown(&self, now: Instant) -> bool {
        menu_button_shown(
            now.saturating_duration_since(self.opened_at),
            self.menu,
            self.pointer,
            now.saturating_duration_since(self.last_moved),
            self.over_button(),
        )
    }
}

/// Whether the MENU button shows (MV-17): for the first
/// [`MENU_BUTTON_AT_START`] after opening; while the menu is open, so the
/// same button closes it; while the pointer is **moving** within
/// [`MENU_BUTTON_ZONE`] of the top-left corner; and while it rests on the
/// button, for up to [`MENU_BUTTON_REST`]. "Moving" is the pointer's own
/// rule ([`CURSOR_HIDES_AFTER`]): a pointer parked in the corner is not
/// asking for a menu, and a button that stayed up under it would sit on
/// the program picture all day — which is what MV-17's unbounded "resting
/// on it" did (V-07).
pub(crate) fn menu_button_shown(
    since_open: Duration,
    menu_open: bool,
    pointer: Option<(f64, f64)>,
    still_for: Duration,
    over_button: bool,
) -> bool {
    if since_open < MENU_BUTTON_AT_START || menu_open {
        return true;
    }
    if over_button && still_for < MENU_BUTTON_REST {
        return true;
    }
    let near = pointer.is_some_and(|(x, y)| x <= MENU_BUTTON_ZONE && y <= MENU_BUTTON_ZONE);
    near && still_for < CURSOR_HIDES_AFTER
}

/// Whether a click at `at` closes an open menu: anywhere but the menu and
/// the MENU button, which have their own say.
pub(crate) fn click_closes_menu(
    at: egui::Pos2,
    menu: Option<egui::Rect>,
    button: Option<egui::Rect>,
) -> bool {
    !menu.is_some_and(|rect| rect.contains(at)) && !button.is_some_and(|rect| rect.contains(at))
}

/// Whether choosing `choice` puts the window's menu away (V-07). The menu
/// stays open while its switches and the tool's lines are used — the
/// owner turned labels off and back on and had to reopen it each time —
/// and closes for what takes the operator somewhere else: the tool's
/// settings, a new window's name field, another window, closing or
/// quitting. The MENU button, Esc and a click outside close it too, but
/// they are not choices.
pub(crate) fn choice_closes_menu(choice: &MenuChoice, tool: &[MenuItem]) -> bool {
    match choice {
        MenuChoice::Window(item) => matches!(
            item,
            WindowItem::Close | WindowItem::Quit | WindowItem::QuitNow
        ),
        MenuChoice::Tool(id) => tool.iter().any(|item| {
            &item.id == id
                && matches!(
                    item.kind,
                    MenuKind::Settings | MenuKind::NewWindow | MenuKind::Window { .. }
                )
        }),
    }
}

/// Whether a key with these modifiers is the fullscreen key with `f`
/// (V-07, the memory rule `platform-standard-shortcuts`): ⌘F on a Mac —
/// and ⌃⌘F, macOS's own, which the menu bar's ⌘F line leaves to the
/// window — and Super+F elsewhere. `command` is ⌘ on a Mac and the Super
/// (logo) key elsewhere; Ctrl+F alone is not fullscreen anywhere, it is
/// every app's Find.
pub(crate) fn fullscreen_key(command: bool, alt: bool) -> bool {
    command && !alt
}

/// Whether the pointer should hide now: fullscreen, nothing on screen that
/// needs it, and still for long enough.
pub(crate) fn cursor_should_hide(
    fullscreen: bool,
    needs_pointer: bool,
    still_for: Duration,
) -> bool {
    fullscreen && !needs_pointer && still_for >= CURSOR_HIDES_AFTER
}

/// When the wall's loop must next wake to hide the pointer, if ever.
///
/// Only while the deadline is still ahead (MV-29). Once it has passed, the
/// wake it asked for has happened and [`cursor_should_hide`] has had its
/// say; a pointer that stayed up then (a window that is not fullscreen, an
/// open menu, a headless wall with no window at all) stays up until
/// something happens — and anything that could change the answer is an
/// event that wakes the loop anyway. Asking for a deadline in the past
/// made the loop never sleep: a whole core, on every headless wall.
pub(crate) fn cursor_hide_wake(
    cursor_hidden: bool,
    last_moved: Instant,
    now: Instant,
) -> Option<Instant> {
    let at = last_moved + CURSOR_HIDES_AFTER;
    (!cursor_hidden && at > now).then_some(at)
}

/// The MENU button: a gear and the word, top-left. Returns whether it was
/// clicked, and where it was drawn.
pub(crate) fn draw_menu_button(ctx: &egui::Context, open: bool) -> (bool, egui::Rect) {
    let shown = egui::Area::new(egui::Id::new("wall-menu-button"))
        .anchor(egui::Align2::LEFT_TOP, MENU_BUTTON_AT)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let text = egui::RichText::new("⚙ MENU").strong().size(15.0);
            let button = egui::Button::new(text)
                .selected(open)
                .min_size(egui::vec2(0.0, 30.0));
            ui.add(button).clicked()
        });
    (shown.inner, shown.response.rect)
}

/// The menu: the window's switches, the tool's lines, and Quit, just below
/// the MENU button (`below`, where it was drawn). Returns what was
/// clicked, if anything, and where the panel was drawn.
///
/// `difference` is whether the wall has a difference tile (MV-12), whose
/// gain and PSNR lines are shown only then. `desk` is whether the window
/// is one of several (V-06), which gets *Close Window* above Quit.
pub(crate) fn draw_menu(
    ctx: &egui::Context,
    title: &str,
    state: &ChromeState,
    tool: &[MenuItem],
    below: Option<egui::Rect>,
    difference: bool,
    desk: bool,
) -> (Option<MenuChoice>, egui::Rect) {
    let top = below.map_or(MENU_BUTTON_AT[1], |button| {
        button.bottom() + MENU_BELOW_BUTTON
    });
    let mut chosen = None;
    let shown = egui::Area::new(egui::Id::new("wall-menu"))
        .anchor(egui::Align2::LEFT_TOP, [MENU_BUTTON_AT[0], top])
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::window(ui.style()).show(ui, |ui| {
                ui.set_min_width(260.0);
                ui.label(egui::RichText::new(title).strong().size(15.0));
                ui.add_space(4.0);
                let mut toggle = |ui: &mut egui::Ui, on: bool, label: &str, item: WindowItem| {
                    let mut value = on;
                    if ui.checkbox(&mut value, label).clicked() {
                        chosen = Some(MenuChoice::Window(item));
                    }
                };
                toggle(ui, state.labels(), "Labels", WindowItem::Labels);
                toggle(ui, state.stats(), "Debug stats", WindowItem::Stats);
                toggle(ui, state.fullscreen(), "Fullscreen", WindowItem::Fullscreen);
                if difference {
                    ui.separator();
                    let gain = ui
                        .horizontal(|ui| {
                            ui.label("Difference gain");
                            let mut picked = None;
                            for gain in crate::difference::GAINS {
                                let on = state.difference_gain() == gain;
                                if ui.selectable_label(on, format!("×{gain}")).clicked() {
                                    picked = Some(gain);
                                }
                            }
                            picked
                        })
                        .inner;
                    toggle(
                        ui,
                        state.difference_psnr(),
                        "Difference PSNR",
                        WindowItem::DifferencePsnr,
                    );
                    if let Some(gain) = gain {
                        chosen = Some(MenuChoice::Window(WindowItem::DifferenceGain(gain)));
                    }
                }
                let (windows, lines): (Vec<&MenuItem>, Vec<&MenuItem>) = tool
                    .iter()
                    .partition(|item| matches!(item.kind, MenuKind::Window { .. }));
                if !lines.is_empty() {
                    ui.separator();
                }
                for item in lines {
                    let clicked = match item.kind {
                        MenuKind::Toggle(on) => {
                            let mut value = on;
                            ui.checkbox(&mut value, item.label.as_str()).clicked()
                        }
                        MenuKind::Action | MenuKind::Settings | MenuKind::NewWindow => {
                            ui.button(item.label.as_str()).clicked()
                        }
                        MenuKind::Unavailable => {
                            ui.add_enabled(false, egui::Button::new(item.label.as_str()));
                            false
                        }
                        // Drawn below, under their own heading.
                        MenuKind::Window { .. } => false,
                    };
                    if let Some(detail) = &item.detail {
                        ui.label(egui::RichText::new(detail).small().weak());
                    }
                    if clicked {
                        chosen = Some(MenuChoice::Tool(item.id.clone()));
                    }
                }
                // V-07: every window the tool has, open or closed — the
                // menu bar's *Window* menu, for a platform with no menu
                // bar. A click opens a closed one or brings an open one
                // forward.
                if !windows.is_empty() {
                    ui.separator();
                    ui.label(egui::RichText::new("Windows").small().weak());
                    for item in windows {
                        let MenuKind::Window { open, this } = item.kind else {
                            continue;
                        };
                        let text = if open {
                            item.label.clone()
                        } else {
                            format!("{} — closed", item.label)
                        };
                        let text = if open {
                            egui::RichText::new(text)
                        } else {
                            egui::RichText::new(text).weak()
                        };
                        if ui.selectable_label(this, text).clicked() && !this {
                            chosen = Some(MenuChoice::Tool(item.id.clone()));
                        }
                    }
                }
                ui.separator();
                if desk && ui.button("Close Window").clicked() {
                    chosen = Some(MenuChoice::Window(WindowItem::Close));
                }
                if ui.button("Quit").clicked() {
                    chosen = Some(MenuChoice::Window(WindowItem::Quit));
                }
                ui.label(egui::RichText::new(menu_hint()).small().weak());
            });
        });
    (chosen, shown.response.rect)
}

/// The menu's last line: its keys, said the way this platform says them.
pub(crate) fn menu_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "F1 shows and hides this · ⌘, Settings\n⌘F fullscreen · Esc leaves it · ⌘Q quits"
    } else {
        "F1 shows and hides this · Ctrl+, Settings\nSuper+F fullscreen · Esc leaves it · Ctrl+Q quits"
    }
}

/// The tool's settings line, if it offers one: what ⌘, and the menu bar's
/// *Settings…* choose.
pub(crate) fn settings_id(tool: &[MenuItem]) -> Option<&str> {
    tool.iter()
        .find(|item| item.kind == MenuKind::Settings)
        .map(|item| item.id.as_str())
}

/// The tool's new-window line, if it offers one: what ⌘N and the menu
/// bar's *New Window…* choose (V-06).
pub(crate) fn new_window_id(tool: &[MenuItem]) -> Option<&str> {
    tool.iter()
        .find(|item| item.kind == MenuKind::NewWindow)
        .map(|item| item.id.as_str())
}

/// A key a menu-bar line answers to, whatever it is already bound to in
/// the window.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BarKey {
    None,
    /// ⌘ and this character.
    Command(char),
    /// F1, on its own.
    F1,
}

/// One line of the Mac menu bar's app menu (MV-17). Platform-neutral so
/// what it says is testable anywhere; `menubar.rs` turns these into
/// `NSMenuItem`s.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BarLine {
    Separator,
    Item {
        title: String,
        key: BarKey,
        /// A tick beside it: a switch that is on.
        checked: bool,
        enabled: bool,
        /// The tool's detail line, as the item's tooltip.
        tip: Option<String>,
        /// What choosing it does. `Quit` is sent as AppKit's own
        /// `terminate:`, so the Dock's Quit and ⌘Q ask the same way.
        choice: MenuChoice,
    },
}

/// The Mac menu bar's two menus (MV-17, V-07): the app menu under the
/// application's name, and — for a tool with windows to manage — a
/// *Window* menu. Empty `window` is no *Window* menu at all.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct BarMenus {
    pub app: Vec<BarLine>,
    pub window: Vec<BarLine>,
}

/// The wall's menus in the Mac menu bar. The app menu: *Settings…* ⌘,
/// first (a Mac app's settings are always there), then the window's menu
/// and fullscreen (⌘F, V-07), the tool's outputs and commands, and Quit
/// ⌘Q last. The *Window* menu (V-07), on a desk or for a tool that lists
/// windows: *New Window…* ⌘N, *Close Window* ⌘W, then every window — the
/// open ones (ticked: the one in front) and, under *Closed*, the rest.
/// `app` is the name the menu bar shows ("LunaLux Multiview"); `desk` is
/// whether the window is one of several (V-06).
///
/// Built only on macOS, where `menubar.rs` shows it; compiled and tested
/// everywhere so what the menu bar says is checked on Linux too.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn bar_menus(
    app: &str,
    state: &ChromeState,
    menu_open: bool,
    tool: &[MenuItem],
    desk: bool,
) -> BarMenus {
    let item = |title: &str, key, checked, enabled, tip: Option<&String>, choice| BarLine::Item {
        title: title.to_string(),
        key,
        checked,
        enabled,
        tip: tip.cloned(),
        choice,
    };
    let mut lines = Vec::new();
    let settings = settings_id(tool);
    if let Some(settings) = tool.iter().find(|line| Some(line.id.as_str()) == settings) {
        lines.push(item(
            "Settings…",
            BarKey::Command(','),
            false,
            true,
            settings.detail.as_ref(),
            MenuChoice::Tool(settings.id.clone()),
        ));
        lines.push(BarLine::Separator);
    }
    lines.push(item(
        if menu_open { "Hide Menu" } else { "Show Menu" },
        BarKey::F1,
        false,
        true,
        None,
        MenuChoice::Window(WindowItem::Menu),
    ));
    // V-07: ⌘F, the key the owner reached for. macOS's own ⌃⌘F still
    // reaches the window, which takes it too.
    lines.push(item(
        "Fullscreen",
        BarKey::Command('f'),
        state.fullscreen(),
        true,
        None,
        MenuChoice::Window(WindowItem::Fullscreen),
    ));
    let new_window = new_window_id(tool);
    let rest: Vec<&MenuItem> = tool
        .iter()
        .filter(|line| {
            Some(line.id.as_str()) != settings
                && Some(line.id.as_str()) != new_window
                && !matches!(line.kind, MenuKind::Window { .. })
        })
        .collect();
    if !rest.is_empty() {
        lines.push(BarLine::Separator);
    }
    for line in rest {
        let (checked, enabled) = match line.kind {
            MenuKind::Toggle(on) => (on, true),
            MenuKind::Action | MenuKind::Settings | MenuKind::NewWindow => (false, true),
            MenuKind::Unavailable | MenuKind::Window { .. } => (false, false),
        };
        lines.push(item(
            &line.label,
            BarKey::None,
            checked,
            enabled,
            line.detail.as_ref(),
            MenuChoice::Tool(line.id.clone()),
        ));
    }
    lines.push(BarLine::Separator);
    lines.push(item(
        &format!("Quit {app}"),
        BarKey::Command('q'),
        false,
        true,
        None,
        MenuChoice::Window(WindowItem::Quit),
    ));

    // The *Window* menu.
    let mut window = Vec::new();
    // V-06: a new window, on the key every Mac app has it on.
    if let Some(line) = tool
        .iter()
        .find(|line| Some(line.id.as_str()) == new_window)
    {
        window.push(item(
            &line.label,
            BarKey::Command('n'),
            false,
            true,
            line.detail.as_ref(),
            MenuChoice::Tool(line.id.clone()),
        ));
    }
    if desk {
        window.push(item(
            "Close Window",
            BarKey::Command('w'),
            false,
            true,
            None,
            MenuChoice::Window(WindowItem::Close),
        ));
    }
    let listed = |open: bool| {
        tool.iter()
            .filter(move |line| matches!(line.kind, MenuKind::Window { open: o, .. } if o == open))
    };
    let mut open = listed(true).peekable();
    if open.peek().is_some() && !window.is_empty() {
        window.push(BarLine::Separator);
    }
    for line in open {
        let this = matches!(line.kind, MenuKind::Window { this: true, .. });
        window.push(item(
            &line.label,
            BarKey::None,
            this,
            true,
            line.detail.as_ref(),
            MenuChoice::Tool(line.id.clone()),
        ));
    }
    let mut closed = listed(false).peekable();
    if closed.peek().is_some() {
        if !window.is_empty() {
            window.push(BarLine::Separator);
        }
        window.push(item(
            "Closed",
            BarKey::None,
            false,
            false,
            None,
            MenuChoice::Window(WindowItem::Menu),
        ));
    }
    for line in closed {
        window.push(item(
            &line.label,
            BarKey::None,
            false,
            true,
            line.detail.as_ref(),
            MenuChoice::Tool(line.id.clone()),
        ));
    }
    BarMenus { app: lines, window }
}

/// What quitting a wall with pictures on it asks. Pure, so the words are
/// testable without a window.
pub(crate) fn quit_prompt(name: &str, showing: usize) -> Vec<String> {
    vec![
        format!("Quit {name}?"),
        match showing {
            1 => "1 tile is showing a picture.".to_string(),
            n => format!("{n} tiles are showing pictures."),
        },
        "The wall leaves the network until it is opened again.".to_string(),
    ]
}

/// What quitting a desk of windows asks (V-06), when any is showing a
/// picture. `app` is what the operator calls it: "LunaLux Viewer".
pub(crate) fn desk_quit_prompt(app: &str, showing: usize) -> Vec<String> {
    vec![
        format!("Quit {app}?"),
        match showing {
            1 => "1 window is showing a picture.".to_string(),
            n => format!("{n} windows are showing pictures."),
        },
        format!("Its windows leave the network until {app} is opened again."),
    ]
}

/// The quit prompt. `Some(true)` to quit, `Some(false)` to stay.
pub(crate) fn draw_quit_confirm(ctx: &egui::Context, lines: &[String]) -> Option<bool> {
    let mut answer = None;
    egui::Area::new(egui::Id::new("wall-quit"))
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::window(ui.style()).show(ui, |ui| {
                let mut lines = lines.iter();
                if let Some(head) = lines.next() {
                    ui.label(egui::RichText::new(head).strong().size(18.0));
                }
                for line in lines {
                    ui.label(line.as_str());
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        answer = Some(false);
                    }
                    let quit =
                        egui::Button::new(egui::RichText::new("Quit").color(egui::Color32::WHITE))
                            .fill(egui::Color32::from_rgb(0xB0, 0x30, 0x30));
                    if ui.add(quit).clicked() {
                        answer = Some(true);
                    }
                });
                let (enter, escape) = ui.input(|input| {
                    (
                        input.key_pressed(egui::Key::Enter),
                        input.key_pressed(egui::Key::Escape),
                    )
                });
                if escape {
                    answer = Some(false);
                } else if enter {
                    answer = Some(true);
                }
                ui.label(
                    egui::RichText::new("Enter quits · Esc stays")
                        .small()
                        .weak(),
                );
            });
        });
    answer
}

/// One reading of a tile's counters, for the debug overlay's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    pub at: Instant,
    pub lost: u64,
    pub damaged: u64,
    /// Nanoseconds spent turning this stream's frames into a picture:
    /// decoding for a compressed stream, upload and unpack for a raw one.
    pub work_ns: u64,
    /// How many frames `work_ns` is spread over.
    pub work_frames: u64,
    /// Frames a compressed stream dropped because its decoder was still
    /// busy with earlier ones (`frames_dropped_decoder_behind`, LX-10);
    /// always 0 for a raw stream, which has no decoder.
    pub behind: u64,
}

/// What a tile's counters did over [`STATS_WINDOW`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MeterWindow {
    pub lost: u64,
    pub damaged: u64,
    /// Mean milliseconds of work per frame over the window, `None` when no
    /// frame was worked on in it.
    pub work_ms: Option<f64>,
    /// Frames dropped with the decoder behind, over the window (V-07).
    pub behind: u64,
    /// How much time the window really covers: less than
    /// [`STATS_WINDOW`] for a tile that has only just started.
    pub span: Duration,
}

/// Every tile's recent counters, so the debug overlay can say "in the
/// last ten seconds" rather than "since the wall opened".
///
/// Keyed by the stream's one-line description, which names its address,
/// rather than by position: a patch moves streams between positions, and
/// a tile that was just routed must not inherit its neighbour's losses.
#[derive(Debug, Default)]
pub(crate) struct TileMeters {
    by_stream: HashMap<String, VecDeque<Sample>>,
}

impl TileMeters {
    /// Keep `sample` if the last one is old enough, and forget what has
    /// fallen out of the window — keeping one sample at or beyond its far
    /// edge, which is what the window is measured against.
    pub fn record(&mut self, key: &str, sample: Sample) {
        let samples = self.by_stream.entry(key.to_string()).or_default();
        if samples
            .back()
            .is_some_and(|last| sample.at.saturating_duration_since(last.at) < SAMPLE_EVERY)
        {
            return;
        }
        samples.push_back(sample);
        while samples.len() > 2
            && sample.at.saturating_duration_since(samples[1].at) >= STATS_WINDOW
        {
            samples.pop_front();
        }
    }

    /// What happened over the window, or `None` before there are two
    /// samples to compare.
    pub fn window(&self, key: &str) -> Option<MeterWindow> {
        let samples = self.by_stream.get(key)?;
        let (first, last) = (samples.front()?, samples.back()?);
        if first.at == last.at {
            return None;
        }
        let frames = last.work_frames.saturating_sub(first.work_frames);
        Some(MeterWindow {
            lost: last.lost.saturating_sub(first.lost),
            damaged: last.damaged.saturating_sub(first.damaged),
            behind: last.behind.saturating_sub(first.behind),
            work_ms: (frames > 0)
                .then(|| last.work_ns.saturating_sub(first.work_ns) as f64 / frames as f64 / 1e6),
            span: last.at.saturating_duration_since(first.at),
        })
    }

    /// Forget streams that are no longer on the wall.
    pub fn keep_only(&mut self, keys: &[&str]) {
        self.by_stream.retain(|key, _| keys.contains(&key.as_str()));
    }
}

/// A tile's counters right now, in the shape [`TileMeters`] keeps.
pub(crate) fn sample(
    stream: &RunningSource,
    session: &lunalux_stream::SessionStatsSnapshot,
    upload: crate::viewstats::UploadCost,
    at: Instant,
) -> Sample {
    let (work_ns, work_frames, behind) = match stream.coded_stats() {
        Some(coded) => (
            coded.decode.total_ns,
            coded.decode.count,
            coded.frames_dropped_decoder_behind,
        ),
        None => (upload.upload_ns + upload.dispatch_ns, upload.frames, 0),
    };
    Sample {
        at,
        lost: session.packets_lost,
        damaged: session.frames_damaged,
        work_ns,
        work_frames,
        behind,
    }
}

/// Where a tile's stream comes from: its destination `address:port`, and
/// the sender's address (the SDP's source filter, else its origin). `None`
/// for whichever the source cannot say. The UMD's small line is these two
/// (MV-18), so the debug block and the UMD cannot disagree.
pub(crate) fn source_endpoint(spec: &SourceSpec) -> (Option<String>, Option<String>) {
    match spec {
        SourceSpec::Live {
            sdp: Some(sdp),
            addr,
            port,
            ..
        } => {
            let Ok(parsed) = lunalux_sdp::parse(&sdp.text) else {
                return (None, None);
            };
            let description = parsed.description;
            let media = description.media.first();
            let address = media
                .and_then(|m| m.connection.as_ref())
                .or(description.connection.as_ref())
                .map(|c| c.address.clone());
            let address = addr.map(|a| a.to_string()).or(address);
            let port = port.or(media.map(|m| m.port));
            let destination = match (address, port) {
                (Some(address), Some(port)) => Some(format!("{address}:{port}")),
                (Some(address), None) => Some(address),
                _ => None,
            };
            // The sender: the address a source-specific stream is filtered
            // to, which is the one the packets come from, else the host
            // that wrote the description (MV-18).
            let filtered = media
                .and_then(|m| m.source_filter.as_ref())
                .and_then(|filter| filter.src_addresses.first())
                .map(|address| address.trim().to_string());
            let origin = description.origin.unicast_address.trim().to_string();
            let origin = filtered
                .into_iter()
                .chain(std::iter::once(origin))
                .find(|address| !address.is_empty() && address != "0.0.0.0");
            (destination, origin)
        }
        SourceSpec::Live {
            sdp: None,
            addr,
            port,
            ..
        } => (
            match (addr, port) {
                (Some(addr), Some(port)) => Some(format!("{addr}:{port}")),
                (Some(addr), None) => Some(addr.to_string()),
                _ => None,
            },
            None,
        ),
        SourceSpec::Synthetic { .. } => (Some("synthetic, on loopback".to_string()), None),
        SourceSpec::Pcap { path, .. } => (
            path.file_name()
                .map(|name| format!("replaying {}", name.to_string_lossy())),
            None,
        ),
    }
}

/// The bottom of a tile's sound meter, in dBFS: quieter reads as nothing.
const METER_FLOOR_DB: f32 = -60.0;

/// Where a meter's bar turns amber: EBU R68's alignment level, −18 dBFS.
const METER_ALIGNMENT_DB: f32 = -18.0;

/// Where it turns red: six decibels from clipping.
const METER_HOT_DB: f32 = -6.0;

/// How far up its bar a channel's peak reaches, 0 to 1, on a scale from
/// [`METER_FLOOR_DB`] to full scale. `level` is linear, 1.0 full scale.
pub(crate) fn meter_fraction(level: f32) -> f32 {
    if level <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * level.log10();
    ((db - METER_FLOOR_DB) / -METER_FLOOR_DB).clamp(0.0, 1.0)
}

/// A channel's bar colour, by its peak.
pub(crate) fn meter_colour(level: f32) -> egui::Color32 {
    let db = if level > 0.0 {
        20.0 * level.log10()
    } else {
        f32::NEG_INFINITY
    };
    if db >= METER_HOT_DB {
        egui::Color32::from_rgb(0xE0, 0x4A, 0x3A)
    } else if db >= METER_ALIGNMENT_DB {
        egui::Color32::from_rgb(0xE0, 0xB0, 0x3A)
    } else {
        egui::Color32::from_rgb(0x5A, 0xC0, 0x6A)
    }
}

/// A tile's sound meter (MV-11): one thin bar per channel, top-right of
/// the tile, in the debug block's style. `levels` are each channel's peak
/// over the last tenth of a second, 1.0 full scale. A channel in the
/// wall's mix (`mixed`, bit 0 for channel 1) has a white mark under its
/// bar (MV-31).
pub(crate) fn draw_sound_meter(
    ctx: &egui::Context,
    index: usize,
    rect: egui::Rect,
    levels: &[f32],
    mixed: u64,
) {
    if levels.is_empty() {
        return;
    }
    const BAR: f32 = 4.0;
    const GAP: f32 = 1.0;
    const MARK: f32 = 3.0;
    let height = (rect.height() * 0.25).clamp(24.0, 80.0);
    let marks = if mixed != 0 { MARK + GAP } else { 0.0 };
    let width = levels.len() as f32 * (BAR + GAP) - GAP;
    egui::Area::new(egui::Id::new(("tile-sound-meter", index)))
        .fixed_pos(egui::pos2(rect.max.x - 4.0, rect.min.y + 4.0))
        .pivot(egui::Align2::RIGHT_TOP)
        .constrain_to(rect)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(0xC0))
                .inner_margin(egui::Margin::same(3))
                .corner_radius(3.0)
                .show(ui, |ui| {
                    let (area, _) = ui.allocate_exact_size(
                        egui::vec2(width, height + marks),
                        egui::Sense::hover(),
                    );
                    let painter = ui.painter();
                    for (channel, level) in levels.iter().enumerate() {
                        let x = area.min.x + channel as f32 * (BAR + GAP);
                        let track = egui::Rect::from_min_size(
                            egui::pos2(x, area.min.y),
                            egui::vec2(BAR, height),
                        );
                        painter.rect_filled(track, 0.0, egui::Color32::from_gray(0x30));
                        let reach = meter_fraction(*level) * height;
                        if reach > 0.0 {
                            painter.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(x, track.max.y - reach),
                                    track.max,
                                ),
                                0.0,
                                meter_colour(*level),
                            );
                        }
                        if channel_mixed(mixed, channel) {
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    egui::pos2(x, track.max.y + GAP),
                                    egui::vec2(BAR, MARK),
                                ),
                                0.0,
                                egui::Color32::WHITE,
                            );
                        }
                    }
                });
        });
}

/// Whether channel `channel` (from 0) is set in a mixed-channels mask.
pub(crate) fn channel_mixed(mask: u64, channel: usize) -> bool {
    channel < 64 && mask & (1 << channel) != 0
}

/// The debug block's lines for one tile. Pure, so the words are testable
/// without a window.
pub(crate) fn debug_lines(
    destination: Option<&str>,
    origin: Option<&str>,
    window: Option<MeterWindow>,
    coded: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    match (destination, origin) {
        (Some(destination), Some(origin)) => lines.push(format!("{destination} from {origin}")),
        (Some(destination), None) => lines.push(destination.to_string()),
        (None, Some(origin)) => lines.push(format!("from {origin}")),
        (None, None) => {}
    }
    let work = if coded { "decode" } else { "upload" };
    match window {
        Some(window) => {
            let span = window.span.min(STATS_WINDOW).as_secs().max(1);
            lines.push(format!(
                "{} lost · {} damaged in {span} s",
                window.lost, window.damaged
            ));
            let mut cost = match window.work_ms {
                Some(ms) => format!("{work} {ms:.2} ms"),
                None => format!("{work} — no frames"),
            };
            // V-07: the bench list's words, said where they are counted —
            // frames a compressed tile dropped because its decoder had not
            // finished the ones before. A raw tile has no decoder to fall
            // behind.
            if coded {
                cost.push_str(&format!(" · decoder behind {}", window.behind));
            }
            lines.push(cost);
        }
        None => lines.push("measuring…".to_string()),
    }
    lines
}

/// The debug block's rate line (MV-20), for a tile keeping one frame in
/// `stride`: what it shows against what the stream sends, so a 30 fps
/// picture is never read as a fault. `None` at full rate, where there is
/// nothing to say.
pub(crate) fn rate_line(stride: u32, stream_fps: Option<f64>) -> Option<String> {
    if stride <= 1 {
        return None;
    }
    let what = match stride {
        2 => "half rate".to_string(),
        n => format!("1 frame in {n}"),
    };
    Some(match stream_fps {
        Some(fps) if fps > 0.0 => format!(
            "{what} · {} of {} fps",
            fps_text(fps / f64::from(stride)),
            fps_text(fps)
        ),
        _ => what,
    })
}

/// A frame rate as people say it: `60`, `29.97`.
fn fps_text(fps: f64) -> String {
    if (fps - fps.round()).abs() < 0.005 {
        format!("{}", fps.round() as u64)
    } else {
        format!("{fps:.2}")
    }
}

/// The debug block's raster line (V-06): the raster the stream is sent
/// at, and the pixels this window actually has for it — the answer to
/// "is it really 4K?". The picture is letterboxed into the tile, so the
/// second figure is the tile's size in device pixels, and the scale says
/// how far the picture was shrunk (or grown) to fit.
pub(crate) fn raster_line(stream: Option<(u32, u32)>, tile: (u32, u32)) -> String {
    let (tw, th) = tile;
    match stream {
        None => format!("raster — · tile {tw}x{th} px"),
        Some((w, h)) if w == 0 || h == 0 => format!("raster — · tile {tw}x{th} px"),
        Some((w, h)) => {
            let scale = (f64::from(tw) / f64::from(w)).min(f64::from(th) / f64::from(h));
            if (scale - 1.0).abs() < 0.005 {
                format!("raster {w}x{h} · shown 1:1")
            } else {
                format!(
                    "raster {w}x{h} · tile {tw}x{th} px ({:.0} %)",
                    scale * 100.0
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MV-11: a meter's scale — nothing at silence, the whole bar at full
    /// scale, halfway at −30 dBFS — and its colours: green below EBU
    /// alignment (−18 dBFS), amber to −6, red above.
    #[test]
    fn a_meter_reads_peaks_on_a_decibel_scale() {
        assert_eq!(meter_fraction(0.0), 0.0);
        assert_eq!(meter_fraction(1.0), 1.0);
        assert!((meter_fraction(10f32.powf(-30.0 / 20.0)) - 0.5).abs() < 1e-4);
        assert_eq!(meter_fraction(1e-6), 0.0, "below the floor is nothing");
        let green = meter_colour(10f32.powf(-24.0 / 20.0));
        let amber = meter_colour(10f32.powf(-12.0 / 20.0));
        let red = meter_colour(10f32.powf(-3.0 / 20.0));
        assert_ne!(green, amber);
        assert_ne!(amber, red);
        assert_eq!(meter_colour(0.0), green, "silence is not a fault");
    }

    /// MV-20: a half-rate tile says so, and what it shows of what is sent.
    #[test]
    fn the_rate_line_says_half_rate_and_what_it_shows() {
        assert_eq!(rate_line(1, Some(60.0)), None);
        assert_eq!(rate_line(0, None), None);
        assert_eq!(
            rate_line(2, Some(60.0)).as_deref(),
            Some("half rate · 30 of 60 fps")
        );
        assert_eq!(
            rate_line(2, Some(59.94)).as_deref(),
            Some("half rate · 29.97 of 59.94 fps")
        );
        assert_eq!(rate_line(2, None).as_deref(), Some("half rate"));
        assert_eq!(
            rate_line(3, Some(60.0)).as_deref(),
            Some("1 frame in 3 · 20 of 60 fps")
        );
    }

    /// A half-rate wall tells the session one frame in two, and a full
    /// one every frame; a change moves the generation like any switch.
    #[test]
    fn the_rate_is_a_stride_and_a_switch() {
        let state = ChromeState::new(true, false, false);
        assert_eq!(state.frame_stride(), 1);
        let seen = state.generation();
        state.set_half_rate(true);
        assert!(state.half_rate());
        assert_eq!(state.frame_stride(), 2);
        assert!(state.generation() > seen);
    }

    /// V-06: "is it really 4K?" has an answer on the window.
    #[test]
    fn the_raster_line_says_what_is_sent_and_what_it_is_shown_at() {
        assert_eq!(
            raster_line(Some((3840, 2160)), (1920, 1080)),
            "raster 3840x2160 · tile 1920x1080 px (50 %)"
        );
        assert_eq!(
            raster_line(Some((1920, 1080)), (1920, 1080)),
            "raster 1920x1080 · shown 1:1"
        );
        assert_eq!(raster_line(None, (960, 540)), "raster — · tile 960x540 px");
    }

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    fn sample(at: Instant, lost: u64, damaged: u64, work_ns: u64, frames: u64) -> Sample {
        Sample {
            at,
            lost,
            damaged,
            work_ns,
            work_frames: frames,
            behind: 0,
        }
    }

    #[test]
    fn a_change_from_either_side_moves_the_generation_and_a_repeat_does_not() {
        let state = ChromeState::new(true, false, false);
        let seen = state.generation();
        state.set_labels(true);
        assert_eq!(state.generation(), seen, "setting what it already was");
        state.set_labels(false);
        assert!(state.generation() > seen);
        assert!(!state.labels());
        let seen = state.generation();
        state.set_fullscreen(true);
        assert!(state.generation() > seen, "the window's report counts too");
        assert!(state.fullscreen());
    }

    #[test]
    fn the_debug_window_is_the_last_ten_seconds_not_the_whole_run() {
        let start = Instant::now();
        let mut meters = TileMeters::default();
        // A burst of 50 lost packets at the start, then nothing for 30 s.
        meters.record("cam", sample(at(start, 0), 0, 0, 0, 0));
        meters.record("cam", sample(at(start, 500), 50, 2, 0, 0));
        for second in 1..=30u64 {
            meters.record(
                "cam",
                sample(
                    at(start, second * 1000),
                    50,
                    2,
                    second * 60 * 1_000_000,
                    second * 60,
                ),
            );
        }
        let window = meters.window("cam").expect("a window");
        assert_eq!(window.lost, 0, "the burst is older than the window");
        assert_eq!(window.damaged, 0);
        assert!(window.span >= STATS_WINDOW, "{:?}", window.span);
        assert!(window.span < STATS_WINDOW + Duration::from_secs(2));
        let ms = window.work_ms.expect("frames were worked on");
        assert!((ms - 1.0).abs() < 1e-9, "{ms}");
    }

    /// V-07: "decoder behind" is counted over the same ten seconds as the
    /// losses, so a decoder's start-up drops age out of it.
    #[test]
    fn decoder_behind_is_the_last_ten_seconds_too() {
        let start = Instant::now();
        let mut meters = TileMeters::default();
        let behind = |at, n| Sample {
            behind: n,
            ..sample(at, 0, 0, 0, 0)
        };
        meters.record("cam", behind(at(start, 0), 0));
        meters.record("cam", behind(at(start, 1000), 9));
        assert_eq!(meters.window("cam").map(|w| w.behind), Some(9));
        for second in 2..=14u64 {
            meters.record("cam", behind(at(start, second * 1000), 9));
        }
        assert_eq!(meters.window("cam").map(|w| w.behind), Some(0));
    }

    #[test]
    fn a_loss_inside_the_window_is_counted() {
        let start = Instant::now();
        let mut meters = TileMeters::default();
        meters.record("cam", sample(at(start, 0), 10, 1, 0, 0));
        meters.record("cam", sample(at(start, 4000), 17, 3, 0, 0));
        let window = meters.window("cam").expect("a window");
        assert_eq!((window.lost, window.damaged), (7, 2));
        assert_eq!(window.work_ms, None, "no frames, no mean — not zero");
        assert_eq!(window.span, Duration::from_secs(4));
    }

    #[test]
    fn samples_closer_than_the_cadence_are_not_kept() {
        let start = Instant::now();
        let mut meters = TileMeters::default();
        meters.record("cam", sample(at(start, 0), 0, 0, 0, 0));
        meters.record("cam", sample(at(start, 100), 5, 0, 0, 0));
        assert_eq!(meters.window("cam"), None, "one sample is not a window");
    }

    #[test]
    fn a_stream_that_left_the_wall_is_forgotten() {
        let start = Instant::now();
        let mut meters = TileMeters::default();
        meters.record("a", sample(at(start, 0), 0, 0, 0, 0));
        meters.record("b", sample(at(start, 0), 0, 0, 0, 0));
        meters.keep_only(&["b"]);
        assert!(!meters.by_stream.contains_key("a"));
        assert!(meters.by_stream.contains_key("b"));
    }

    #[test]
    fn the_debug_block_names_the_source_and_its_recent_health() {
        let lines = debug_lines(
            Some("239.21.10.1:5004"),
            Some("10.0.0.12"),
            Some(MeterWindow {
                lost: 3,
                damaged: 1,
                work_ms: Some(1.4219),
                behind: 2,
                span: Duration::from_secs(10),
            }),
            true,
        );
        assert_eq!(
            lines,
            vec![
                "239.21.10.1:5004 from 10.0.0.12".to_string(),
                "3 lost · 1 damaged in 10 s".to_string(),
                "decode 1.42 ms · decoder behind 2".to_string(),
            ]
        );
        // V-07: a raw tile has no decoder, so no such words.
        let raw = debug_lines(
            None,
            None,
            Some(MeterWindow {
                lost: 0,
                damaged: 0,
                work_ms: Some(0.5),
                behind: 0,
                span: Duration::from_secs(10),
            }),
            false,
        );
        assert_eq!(raw[1], "upload 0.50 ms");
        let raw = debug_lines(Some("239.21.10.2:5004"), None, None, false);
        assert_eq!(raw, vec!["239.21.10.2:5004", "measuring…"]);
    }

    #[test]
    fn a_tiles_address_and_host_come_from_its_sdp() {
        let spec = SourceSpec::Live {
            sdp: Some(crate::source::SdpInput {
                what: "test".to_string(),
                text: "v=0\r\no=- 1 1 IN IP4 10.0.0.12\r\ns=Pattern 1\r\nt=0 0\r\n\
                       m=video 5004 RTP/AVP 96\r\nc=IN IP4 239.21.10.1/64\r\n\
                       a=rtpmap:96 raw/90000\r\n"
                    .to_string(),
                name: None,
            }),
            addr: None,
            port: None,
            width: None,
            height: None,
            payload_type: None,
            iface: None,
            codec_dir: None,
        };
        assert_eq!(
            source_endpoint(&spec),
            (
                Some("239.21.10.1:5004".to_string()),
                Some("10.0.0.12".to_string())
            )
        );
    }

    #[test]
    fn quitting_a_wall_says_what_it_would_take_off_the_air() {
        let lines = quit_prompt("Multiview 1", 3);
        assert_eq!(lines[0], "Quit Multiview 1?");
        assert_eq!(lines[1], "3 tiles are showing pictures.");
        assert_eq!(quit_prompt("Wall", 1)[1], "1 tile is showing a picture.");
    }

    #[test]
    fn the_pointer_hides_only_in_fullscreen_only_when_still_and_never_over_a_menu() {
        let long = CURSOR_HIDES_AFTER + Duration::from_millis(1);
        assert!(cursor_should_hide(true, false, long));
        assert!(!cursor_should_hide(false, false, long), "a window keeps it");
        assert!(!cursor_should_hide(true, true, long), "the menu needs it");
        assert!(!cursor_should_hide(true, false, Duration::from_millis(500)));
    }

    /// MV-29: the loop wakes for the pointer only while hiding it is still
    /// ahead. A deadline left in the past spun a headless wall's main
    /// thread at a whole core.
    #[test]
    fn the_loop_wakes_to_hide_the_pointer_only_while_that_is_still_ahead() {
        let moved = Instant::now();
        let soon = moved + Duration::from_millis(500);
        assert_eq!(
            cursor_hide_wake(false, moved, soon),
            Some(moved + CURSOR_HIDES_AFTER)
        );
        let later = moved + CURSOR_HIDES_AFTER + Duration::from_secs(5);
        assert_eq!(
            cursor_hide_wake(false, moved, later),
            None,
            "a pointer that did not hide when its time came is not a reason to wake"
        );
        assert_eq!(cursor_hide_wake(true, moved, soon), None, "already hidden");
    }

    #[test]
    fn the_menu_button_shows_for_the_first_thirty_seconds_wherever_the_pointer_is() {
        let still = Duration::from_secs(60);
        let middle = Some((800.0, 500.0));
        assert!(menu_button_shown(Duration::ZERO, false, None, still, false));
        assert!(menu_button_shown(
            Duration::from_secs(29),
            false,
            middle,
            still,
            false
        ));
        assert!(!menu_button_shown(
            MENU_BUTTON_AT_START,
            false,
            middle,
            Duration::ZERO,
            false
        ));
    }

    #[test]
    fn after_that_it_shows_for_a_pointer_moving_near_the_top_left_and_not_one_parked_there() {
        let later = Duration::from_secs(120);
        let moving = Duration::from_millis(100);
        let parked = CURSOR_HIDES_AFTER;
        assert!(menu_button_shown(
            later,
            false,
            Some((140.0, 20.0)),
            moving,
            false
        ));
        assert!(menu_button_shown(
            later,
            false,
            Some((0.0, 150.0)),
            moving,
            false
        ));
        assert!(!menu_button_shown(
            later,
            false,
            Some((151.0, 20.0)),
            moving,
            false
        ));
        assert!(!menu_button_shown(
            later,
            false,
            Some((20.0, 400.0)),
            moving,
            false
        ));
        assert!(
            !menu_button_shown(later, false, None, moving, false),
            "off the window"
        );
        assert!(
            !menu_button_shown(later, false, Some((5.0, 5.0)), parked, false),
            "a pointer parked in the corner is not asking for a menu"
        );
        assert!(
            menu_button_shown(later, false, Some((20.0, 20.0)), parked, true),
            "but one resting on the button keeps it for a while"
        );
        assert!(
            menu_button_shown(later, true, None, parked, false),
            "an open menu keeps the button that closes it"
        );
    }

    /// V-07, bench day 3: *"on first open the menu button stays
    /// indefinitely"*. Whatever the pointer did — nothing at all, or came
    /// to rest on the button — the button goes once the first thirty
    /// seconds and a pointer's rest are over.
    #[test]
    fn the_menu_button_goes_on_its_own_with_or_without_the_pointer() {
        let after_start = MENU_BUTTON_AT_START + Duration::from_millis(1);
        let never_moved = after_start;
        assert!(!menu_button_shown(
            after_start,
            false,
            None,
            never_moved,
            false
        ));
        let on_it = Some((20.0, 20.0));
        assert!(
            !menu_button_shown(after_start, false, on_it, MENU_BUTTON_REST, true),
            "a pointer parked on the button no longer keeps it for ever"
        );
        assert!(
            !menu_button_shown(Duration::from_secs(3600), false, on_it, never_moved, true),
            "nor one the window last saw there an hour ago"
        );
    }

    /// V-07: *"clicking the checkbox to enable or disable labels causes the
    /// menu to hide"*. Switches keep the menu open; what takes the operator
    /// elsewhere closes it.
    #[test]
    fn the_menu_stays_open_while_its_switches_are_used() {
        let mut tool = tool_lines();
        tool.push(MenuItem {
            id: "new".to_string(),
            label: "New Window…".to_string(),
            detail: None,
            kind: MenuKind::NewWindow,
        });
        tool.push(MenuItem {
            id: "window:2".to_string(),
            label: "Wide".to_string(),
            detail: None,
            kind: MenuKind::Window {
                open: true,
                this: false,
            },
        });
        let stays = |choice: MenuChoice| !choice_closes_menu(&choice, &tool);
        assert!(stays(MenuChoice::Window(WindowItem::Labels)));
        assert!(stays(MenuChoice::Window(WindowItem::Stats)));
        assert!(stays(MenuChoice::Window(WindowItem::Fullscreen)));
        assert!(stays(MenuChoice::Window(WindowItem::DifferenceGain(16))));
        assert!(stays(MenuChoice::Tool("resend".to_string())), "an output");
        assert!(
            stays(MenuChoice::Tool("monitor:3".to_string())),
            "a tile's sound"
        );
        assert!(!stays(MenuChoice::Tool("page".to_string())), "settings");
        assert!(!stays(MenuChoice::Tool("new".to_string())), "a name field");
        assert!(
            !stays(MenuChoice::Tool("window:2".to_string())),
            "another window"
        );
        assert!(!stays(MenuChoice::Window(WindowItem::Quit)));
        assert!(!stays(MenuChoice::Window(WindowItem::Close)));
    }

    /// V-07 and the memory rule `platform-standard-shortcuts`: ⌘F (and
    /// ⌃⌘F) on a Mac, Super+F elsewhere; never with Option/Alt.
    #[test]
    fn fullscreen_is_the_command_key_and_f() {
        assert!(fullscreen_key(true, false));
        assert!(!fullscreen_key(false, false), "plain f is not fullscreen");
        assert!(!fullscreen_key(true, true), "⌥⌘F / Super+Alt+F is not");
    }

    #[test]
    fn a_click_outside_the_menu_and_its_button_closes_it() {
        let button = egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(80.0, 30.0));
        let menu = egui::Rect::from_min_size(egui::pos2(10.0, 46.0), egui::vec2(260.0, 300.0));
        assert!(!click_closes_menu(
            egui::pos2(20.0, 20.0),
            Some(menu),
            Some(button)
        ));
        assert!(!click_closes_menu(
            egui::pos2(100.0, 100.0),
            Some(menu),
            Some(button)
        ));
        assert!(click_closes_menu(
            egui::pos2(600.0, 100.0),
            Some(menu),
            Some(button)
        ));
    }

    fn tool_lines() -> Vec<MenuItem> {
        vec![
            MenuItem {
                id: "resend".to_string(),
                label: "Compressed output".to_string(),
                detail: Some("3840x2160 60 to 239.20.2.1:5004".to_string()),
                kind: MenuKind::Toggle(true),
            },
            MenuItem {
                id: "resend20".to_string(),
                label: "Uncompressed output".to_string(),
                detail: Some("Needs macOS for now.".to_string()),
                kind: MenuKind::Unavailable,
            },
            MenuItem {
                id: "page".to_string(),
                label: "Settings…".to_string(),
                detail: Some("http://127.0.0.1:7820/".to_string()),
                kind: MenuKind::Settings,
            },
        ]
    }

    fn titles(lines: &[BarLine]) -> Vec<String> {
        lines
            .iter()
            .map(|line| match line {
                BarLine::Separator => "-".to_string(),
                BarLine::Item { title, .. } => title.clone(),
            })
            .collect()
    }

    #[test]
    fn the_menu_bar_has_settings_on_command_comma_first_and_quit_on_command_q_last() {
        let state = ChromeState::new(true, false, true);
        let menus = bar_menus("LunaLux Multiview", &state, false, &tool_lines(), false);
        let lines = &menus.app;
        assert_eq!(
            titles(lines),
            vec![
                "Settings…",
                "-",
                "Show Menu",
                "Fullscreen",
                "-",
                "Compressed output",
                "Uncompressed output",
                "-",
                "Quit LunaLux Multiview",
            ]
        );
        assert!(menus.window.is_empty(), "a wall has no Window menu");
        let BarLine::Item {
            key, choice, tip, ..
        } = &lines[0]
        else {
            panic!("settings first");
        };
        assert_eq!(*key, BarKey::Command(','));
        assert_eq!(*choice, MenuChoice::Tool("page".to_string()));
        assert_eq!(tip.as_deref(), Some("http://127.0.0.1:7820/"));
        let BarLine::Item { key, choice, .. } = lines.last().expect("a quit") else {
            panic!("quit last");
        };
        assert_eq!(*key, BarKey::Command('q'));
        assert_eq!(*choice, MenuChoice::Window(WindowItem::Quit));
    }

    #[test]
    fn the_menu_bar_says_what_each_switch_is_now() {
        let state = ChromeState::new(true, false, true);
        let lines = bar_menus("LunaLux Multiview", &state, true, &tool_lines(), false).app;
        let find = |name: &str| {
            lines
                .iter()
                .find_map(|line| match line {
                    BarLine::Item {
                        title,
                        checked,
                        enabled,
                        key,
                        ..
                    } if title == name => Some((*checked, *enabled, *key)),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no {name}"))
        };
        assert_eq!(
            find("Hide Menu"),
            (false, true, BarKey::F1),
            "the menu is open"
        );
        assert_eq!(
            find("Fullscreen"),
            (true, true, BarKey::Command('f')),
            "V-07: ⌘F, the Mac's own"
        );
        assert_eq!(find("Compressed output"), (true, true, BarKey::None));
        assert_eq!(find("Uncompressed output"), (false, false, BarKey::None));
    }

    #[test]
    fn a_tool_with_no_settings_gets_no_settings_line() {
        let state = ChromeState::new(true, false, false);
        let menus = bar_menus("Wall", &state, false, &[], false);
        assert_eq!(
            titles(&menus.app),
            vec!["Show Menu", "Fullscreen", "-", "Quit Wall"]
        );
        assert_eq!(settings_id(&[]), None);
        assert_eq!(settings_id(&tool_lines()), Some("page"));
    }

    /// V-07: *"I wish I had a way to manage the viewer windows from the
    /// menubar menu"*. A desk's *Window* menu: New Window… ⌘N, Close
    /// Window ⌘W, the open windows (the one in front ticked), and the
    /// closed ones under their own heading — each a click away.
    #[test]
    fn a_desk_has_a_window_menu_listing_every_window() {
        let state = ChromeState::new(true, false, false);
        let window = |id: &str, label: &str, open: bool, this: bool| MenuItem {
            id: format!("window:{id}"),
            label: label.to_string(),
            detail: None,
            kind: MenuKind::Window { open, this },
        };
        let mut tool = tool_lines();
        tool.push(MenuItem {
            id: "new".to_string(),
            label: "New Window…".to_string(),
            detail: None,
            kind: MenuKind::NewWindow,
        });
        tool.push(window("1", "Program", true, true));
        tool.push(window("2", "Raichu", false, false));
        tool.push(window("3", "Wide", true, false));
        let menus = bar_menus("LunaLux Viewer", &state, false, &tool, true);
        assert_eq!(
            titles(&menus.window),
            vec![
                "New Window…",
                "Close Window",
                "-",
                "Program",
                "Wide",
                "-",
                "Closed",
                "Raichu",
            ]
        );
        let line = |title: &str| {
            menus
                .window
                .iter()
                .find_map(|line| match line {
                    BarLine::Item {
                        title: t,
                        key,
                        checked,
                        enabled,
                        choice,
                        ..
                    } if t == title => Some((*key, *checked, *enabled, choice.clone())),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("no {title}"))
        };
        assert_eq!(line("New Window…").0, BarKey::Command('n'));
        assert_eq!(
            line("Close Window"),
            (
                BarKey::Command('w'),
                false,
                true,
                MenuChoice::Window(WindowItem::Close)
            )
        );
        assert!(line("Program").1, "the window in front is ticked");
        assert!(!line("Wide").1);
        assert!(!line("Closed").2, "a heading, not a command");
        assert_eq!(
            line("Raichu").3,
            MenuChoice::Tool("window:2".to_string()),
            "a closed window is a click away from open"
        );
        // Not again in the app menu.
        let app = titles(&menus.app);
        for gone in ["New Window…", "Program", "Raichu", "Wide"] {
            assert!(!app.iter().any(|t| t == gone), "{gone} in {app:?}");
        }
        assert_eq!(new_window_id(&tool), Some("new"));
    }
}
