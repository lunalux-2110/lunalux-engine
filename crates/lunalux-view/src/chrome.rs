//! MV-10: what a multiviewer window does that a viewer window does not —
//! a menu, a hot corner, a pointer that gets out of the way, and a quit
//! that asks first.
//!
//! The owner's bench notes of 2026-09-26 are the specification, and each
//! piece here answers one of them:
//!
//! - *"It should have a menu that can be shown and hidden with a keyboard
//!   hotkey"* — ⌘, or F1 (Ctrl+, off macOS) opens [`draw_menu`]'s panel:
//!   labels, debug stats, the wall's outputs, fullscreen, settings, quit.
//! - *"I'd like a hot corner menu … top left"* — in fullscreen, the pointer
//!   reaching the top-left corner opens the same menu, and wandering away
//!   from it closes it again.
//! - *"Fullscreening the multiviewer should hide the mouse when it's not
//!   moving"* — [`CURSOR_HIDES_AFTER`].
//! - *"I couldn't figure out how to get the mv out of full screen. I hit
//!   escape, I think it quit."* — on a wall, Escape leaves fullscreen and
//!   never quits; ⌘Q (Ctrl+Q) quits, and asks first while tiles are
//!   showing pictures, and so does the window's close button.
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
//! only while the menu is open and whose `choose` must return at once:
//! this is the thread that owes the mouse an answer (V-02).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::source::{RunningSource, SourceSpec};

/// How long the pointer has to be still, over a fullscreen wall, before
/// it hides. The owner's number is "when it's not moving"; two seconds is
/// long enough not to vanish under a hand that is still deciding where to
/// click, and short enough that a wall on a monitor across the room does
/// not wear a cursor for long.
pub const CURSOR_HIDES_AFTER: Duration = Duration::from_secs(2);

/// How close to the top-left corner, in points, counts as the hot corner.
/// A few points rather than exactly zero: a pointer thrown into a corner
/// lands on the edge pixel, but a slow approach can stop one short.
pub(crate) const HOT_CORNER_POINTS: f64 = 6.0;

/// How far past the menu the pointer may wander before a menu the hot
/// corner opened closes itself. A menu opened from the keyboard stays
/// until it is closed from the keyboard or by a click.
pub(crate) const CORNER_MENU_SLACK: f32 = 48.0;

/// The debug overlay's window: lost and damaged counts are "in the last
/// ten seconds" because a running total on a wall that has been up all
/// week says nothing about whether the picture is broken *now*.
pub const STATS_WINDOW: Duration = Duration::from_secs(10);

/// How often a tile's counters are sampled for [`STATS_WINDOW`]. Twenty
/// samples a window is plenty for a figure an operator reads, and the
/// sampling is a handful of atomic loads.
const SAMPLE_EVERY: Duration = Duration::from_millis(500);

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
    generation: AtomicU64,
}

impl ChromeState {
    /// Settings as the wall was saved.
    pub fn new(labels: bool, stats: bool, fullscreen: bool) -> Self {
        Self {
            labels: AtomicBool::new(labels),
            umd_name: AtomicBool::new(true),
            umd_address: AtomicBool::new(true),
            stats: AtomicBool::new(stats),
            fullscreen: AtomicBool::new(fullscreen),
            generation: AtomicU64::new(0),
        }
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
    /// Shown, greyed, and not clickable: the detail line says why.
    Unavailable,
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
    /// Quit, asking first if there are pictures on the wall.
    Quit,
    /// Quit, already asked.
    QuitNow,
}

/// What a click in the menu asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MenuChoice {
    Window(WindowItem),
    Tool(String),
}

/// Where the menu is, while it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MenuOpen {
    /// Opened by the hot corner, and so closed by leaving it.
    pub by_corner: bool,
}

/// The wall's window-thread state.
pub(crate) struct WallUi {
    pub chrome: WallChrome,
    pub menu: Option<MenuOpen>,
    /// Where the menu was drawn last, in points, for the hot corner's
    /// close-on-leave.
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
        Self {
            chrome,
            menu: None,
            menu_rect: None,
            confirm_quit: false,
            last_moved: Instant::now(),
            cursor_hidden: false,
            pointer: None,
            meters: TileMeters::default(),
            pending: Vec::new(),
        }
    }

    /// Whether anything is on screen that the pointer has to stay visible
    /// for.
    pub fn needs_pointer(&self) -> bool {
        self.menu.is_some() || self.confirm_quit
    }
}

/// Whether a pointer at `(x, y)` points is in the hot corner.
pub(crate) fn in_hot_corner(x: f64, y: f64) -> bool {
    x <= HOT_CORNER_POINTS && y <= HOT_CORNER_POINTS
}

/// Whether the pointer has wandered far enough from a corner-opened menu
/// to close it.
pub(crate) fn left_menu(menu: egui::Rect, x: f64, y: f64) -> bool {
    !menu
        .expand(CORNER_MENU_SLACK)
        .contains(egui::pos2(x as f32, y as f32))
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

/// The menu: the window's switches, the tool's lines, and Quit. Returns
/// what was clicked, if anything, and where the panel was drawn.
pub(crate) fn draw_menu(
    ctx: &egui::Context,
    title: &str,
    state: &ChromeState,
    tool: &[MenuItem],
    hint: &str,
) -> (Option<MenuChoice>, Option<egui::Rect>) {
    let mut chosen = None;
    let shown = egui::Area::new(egui::Id::new("wall-menu"))
        .anchor(egui::Align2::LEFT_TOP, [10.0, 10.0])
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
                if !tool.is_empty() {
                    ui.separator();
                }
                for item in tool {
                    let clicked = match item.kind {
                        MenuKind::Toggle(on) => {
                            let mut value = on;
                            ui.checkbox(&mut value, item.label.as_str()).clicked()
                        }
                        MenuKind::Action => ui.button(item.label.as_str()).clicked(),
                        MenuKind::Unavailable => {
                            ui.add_enabled(false, egui::Button::new(item.label.as_str()));
                            false
                        }
                    };
                    if let Some(detail) = &item.detail {
                        ui.label(egui::RichText::new(detail).small().weak());
                    }
                    if clicked {
                        chosen = Some(MenuChoice::Tool(item.id.clone()));
                    }
                }
                ui.separator();
                if ui.button("Quit").clicked() {
                    chosen = Some(MenuChoice::Window(WindowItem::Quit));
                }
                ui.label(egui::RichText::new(hint).small().weak());
            });
        });
    (chosen, Some(shown.response.rect))
}

/// The key that opens the menu, said the way this platform says it.
pub(crate) fn menu_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘, or F1 hides this · Esc leaves fullscreen · ⌘Q quits"
    } else {
        "Ctrl+, or F1 hides this · Esc leaves fullscreen · Ctrl+Q quits"
    }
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
}

/// What a tile's counters did over [`STATS_WINDOW`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MeterWindow {
    pub lost: u64,
    pub damaged: u64,
    /// Mean milliseconds of work per frame over the window, `None` when no
    /// frame was worked on in it.
    pub work_ms: Option<f64>,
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
    let (work_ns, work_frames) = match stream.coded_stats() {
        Some(coded) => (coded.decode.total_ns, coded.decode.count),
        None => (upload.upload_ns + upload.dispatch_ns, upload.frames),
    };
    Sample {
        at,
        lost: session.packets_lost,
        damaged: session.frames_damaged,
        work_ns,
        work_frames,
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
            lines.push(match window.work_ms {
                Some(ms) => format!("{work} {ms:.2} ms"),
                None => format!("{work} — no frames"),
            });
        }
        None => lines.push("measuring…".to_string()),
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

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
                span: Duration::from_secs(10),
            }),
            true,
        );
        assert_eq!(
            lines,
            vec![
                "239.21.10.1:5004 from 10.0.0.12".to_string(),
                "3 lost · 1 damaged in 10 s".to_string(),
                "decode 1.42 ms".to_string(),
            ]
        );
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

    #[test]
    fn the_hot_corner_is_the_top_left_and_leaving_the_menu_closes_it() {
        assert!(in_hot_corner(0.0, 0.0));
        assert!(in_hot_corner(3.0, 5.0));
        assert!(!in_hot_corner(40.0, 0.0));
        let menu = egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(260.0, 300.0));
        assert!(!left_menu(menu, 100.0, 100.0), "inside");
        assert!(
            !left_menu(menu, 290.0, 100.0),
            "just outside, inside the slack"
        );
        assert!(left_menu(menu, 600.0, 100.0), "well away");
    }
}
