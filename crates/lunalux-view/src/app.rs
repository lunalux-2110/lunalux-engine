//! The window: winit for the event loop and input, wgpu for the frame
//! path, egui for the overlay — on two threads, which is the whole of
//! P-02.
//!
//! ADR 0004 is explicit that this tool is throwaway-adjacent and that its
//! value is proving the wgpu video path, not its chrome — so this module
//! is short on purpose. What it keeps is the *window thread*: winit
//! events, egui's input and layout, and the lifecycle. The GPU is next
//! door, in [`crate::render`].
//!
//! ```text
//!   window thread                       render thread
//!   ─────────────                       ─────────────
//!   winit event ─▶ egui input           for each stream:
//!   overlay pass ─▶ tessellate           DisplayPacer::tick ─▶ upload +
//!        │                                        │            dispatch
//!        └──────── ToRender::Overlay ──▶ ┌────────┘
//!                                        ▼
//!                             RGBA8 texture ─▶ blit into that stream's
//!                                              cell of the grid
//!                                                   │
//!                                       egui overlay on top
//!                                                   ▼
//!                                              present (vsync)
//! ```
//!
//! Five decisions worth stating:
//!
//! - **Nothing on this thread waits for the GPU** (P-02). macOS begins a
//!   window drag only once AppKit has the mouse-down, and it gets that by
//!   running the main thread's run loop; a viewer that presents inline is
//!   a viewer whose main thread is inside `get_current_texture` when the
//!   click lands. Measured with three 1080p60 streams before the split:
//!   p50 8.4 ms, p99 43.8 ms, worst 270 ms before the loop could answer.
//!   The event loop now sends and returns, and `--input-latency` is how
//!   that claim is checked rather than felt.
//! - **The frame to show is chosen by `DisplayPacer`, not by the queue.**
//!   M3-01's viewer took the newest queued frame every redraw, which is
//!   right about the long run and wrong about every individual refresh:
//!   with two free-running clocks (ADR 0010) and ordinary arrival jitter,
//!   "whatever is queued" judders on a stream that is perfect. The pacer
//!   instead keeps a schedule derived from the session's measured sender
//!   rate and reports its repeats and skips as counts. What the viewer
//!   adds is only the vsync tick and the picture. There is one pacer per
//!   stream, because two senders' clocks are two clocks.
//! - **The render loop is still driven by vsync, not by frame arrival** —
//!   `PresentMode::Fifo` paces the render thread now instead of this one,
//!   and the stream's rate is reported separately. Making the window
//!   redraw on frame arrival instead would hide exactly the mismatch
//!   (stream fps vs display fps) a person opens this tool to see, and
//!   would leave the pacer nothing to pace against.
//! - **Several streams share one window, as a grid** (M4-14). Not because
//!   a grid is nicer than several windows, but because it keeps the
//!   sentence above true: one surface means one present per refresh, so
//!   vsync still paces the render loop and the pacers still schedule
//!   against a cadence that exists. Everything per-stream — pacer,
//!   counters, unpacker, texture — is per-tile; everything per-window —
//!   device, surface, overlay — is allocated once however many streams
//!   there are.
//! - **Closing is a handshake, and this thread never waits for the render
//!   thread** (V-02). The arrow back up the diagram is not decoration: a
//!   render thread mid-pass is inside winit's `pre_present_notify`, which
//!   on macOS is a synchronous dispatch *to this thread*, so this thread
//!   waiting on that one is a deadlock and not a wait. The first thing the
//!   original P-02 split got wrong was to join here, and a beachball on
//!   the close button is what that cost. So
//!   [`Viewer::begin_shutdown`] only asks, keeps the run loop turning
//!   — which is what lets the render thread finish at all — and
//!   [`Viewer::finish`] tears down when the render thread reports
//!   [`FromRender::Stopped`], or when [`STOP_GRACE`] says it never will.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

use lunalux_stream::{DisplayPacer, PacingStats, SessionStatsSnapshot};

use crate::gpu::GpuContext;
use crate::layout::{Composition, Layout};
use crate::render::{FromRender, RenderSetup, RenderThread, Textures, ToRender};
use crate::responsiveness::{self, InputLatency, LatencyReport, Probe};
use crate::snapshot::Snapshot;
use crate::source::{RunningSource, RunningSources};
use crate::viewstats::{UploadCost, ViewStats};

/// Size of one grid cell when the window opens. Deliberately not
/// 1920x1080: the picture is letterboxed into whatever its cell is, and
/// starting at a size no stream has keeps that path honest from the first
/// redraw. A one-stream window is one cell, which is the size this viewer
/// has always opened at.
pub(crate) const INITIAL_CELL: (u32, u32) = (960, 540);

/// The largest window the viewer opens on its own, in logical pixels. A
/// four-cell grid at [`INITIAL_CELL`] would be 1920x1080 of window
/// furniture on a laptop screen; the grid is scaled down to fit inside
/// this instead, and the operator can resize to whatever they actually
/// have.
pub(crate) const MAX_INITIAL_WINDOW: (u32, u32) = (1440, 900);

/// How long this thread will go without laying the overlay out again when
/// the render thread has stopped asking it to.
///
/// In the ordinary case the cadence comes from the render thread: it asks
/// for an overlay once per pass, so the numbers are laid out exactly as
/// often as they are painted. This is the floor under that — an occluded
/// window renders ten times a second, and a window whose render thread is
/// wedged should still have a clock ticking on its no-signal card rather
/// than a frozen one.
const OVERLAY_FALLBACK_INTERVAL: Duration = Duration::from_millis(100);

/// How long the window will stay open, still pumping its run loop, waiting
/// for the render thread to say it has stopped.
///
/// The ordinary wait is one pass — a present, a release of the device and
/// the surface — so a few milliseconds, and nobody sees it. This is the
/// bound for the case where that never comes: a render thread that
/// panicked before it could say so, or one wedged on something. The window
/// closes anyway when it expires, because V-02's rule is that the window
/// thread must never be at the mercy of the render thread; what it costs
/// is that run's counters, which is the right price for a window that
/// always closes.
const STOP_GRACE: Duration = Duration::from_millis(500);

/// How long after the window opens [`RunOptions::on_first_frame`] waits for
/// a presented frame before it is called anyway (MV-26). A first frame
/// takes ~0.3 s on the-brain; a window that has none after this has no
/// drawable, and the streams held back for it must not wait for ever.
pub const FIRST_FRAME_PATIENCE: Duration = Duration::from_secs(3);

/// What one stream's completed run measured.
#[derive(Debug, Default)]
pub struct StreamReport {
    /// The short name of the stream these numbers are about.
    pub label: String,
    pub session: SessionStatsSnapshot,
    /// A compressed stream's own counters, final as `session` is — the
    /// numbers only a -22 stream has (decode time, frames its decoder was
    /// too busy for; LX-10). `None` for a raw stream.
    pub coded: Option<lunalux_stream::CodedSessionStatsSnapshot>,
    pub pacing: PacingStats,
    /// What this stream's frames cost to put on the GPU (research 06
    /// item 3, measured at last).
    pub upload: UploadCost,
}

/// What a completed run measured, one entry per stream, in the order the
/// streams were given on the command line.
#[derive(Debug, Default)]
pub struct RunReport {
    pub streams: Vec<StreamReport>,
    /// How long the window took to answer a wake-up posted at its event
    /// loop, when [`RunOptions::measure_input_latency`] asked. This is the
    /// P-02 number: the wait before a mousedown can start a drag.
    pub input_latency: Option<InputLatencyReport>,
}

/// What the input-latency measurement found, split at the point the
/// window had finished opening.
///
/// Both halves are reported. Opening a window costs the main thread real
/// time on any platform — a device, a surface, the first pipelines — and
/// that time is in `whole_run` rather than quietly dropped; `settled` is
/// the same measurement over the part of the run where there was a picture
/// to drag, which is what P-02's acceptance is about.
#[derive(Debug, Default, Clone, Copy)]
pub struct InputLatencyReport {
    pub whole_run: LatencyReport,
    pub settled: LatencyReport,
}

/// LunaLux Viewer's desktop identity on Linux: the name of the `.desktop`
/// file its launcher is installed as, and so what GNOME matches a window
/// against to find its icon. The reverse-DNS form is the one the Desktop
/// Entry spec asks for, and the same one the Mac bundle's
/// `CFBundleIdentifier` already uses (`scripts/lib-build.sh`).
pub const VIEWER_APP_ID: &str = "org.lunalux.viewer";

/// LunaLux Multiviewer's; see [`VIEWER_APP_ID`].
pub const MULTIVIEW_APP_ID: &str = "org.lunalux.multiview";

/// Facts about this window's role that the overlay shows but the render
/// path never uses: whose destination this is, and which interface joins
/// happen on. Both optional — a bare `viewer-dev --addr …` has neither.
#[derive(Default, Clone)]
pub struct WindowIdentity {
    pub identity: Option<String>,
    pub iface: Option<String>,
}

/// Everything a run is other than its streams: how long to run for, what
/// to write out, whose window this is, and whether to measure the window's
/// own responsiveness while it runs.
#[derive(Default)]
pub struct RunOptions {
    /// Close on our own after this long, printing the counters. Makes a
    /// run a repeatable measurement (open, show, report, exit) rather than
    /// something a person has to close by hand, which is how the M3 demo
    /// gets checked in CI or in a session log.
    pub duration: Option<Duration>,
    pub snapshot: Option<Snapshot>,
    pub who: WindowIdentity,
    /// Measure input latency and report it (P-02's `--input-latency`).
    pub measure_input_latency: bool,
    /// Resize the window on a timer, this often, for as long as the run
    /// lasts (P-02's `--resize-stress`).
    pub resize_stress: Option<Duration>,
    /// Open the window filling the monitor it lands on, with no decoration
    /// (LX-03's `--fullscreen`).
    ///
    /// Borderless-fullscreen rather than an exclusive video mode: the
    /// window takes the screen's *current* mode instead of asking the
    /// compositor to change it. A monitor a mode-set surprises is a
    /// monitor that blanks for two seconds in the middle of a show, and
    /// this viewer is a confidence monitor — the operator's own display
    /// settings are the ones it should honour.
    ///
    /// **What it cannot promise is a frame rate.** A window presents at
    /// the display's refresh, so a 60 fps stream on a 30 Hz panel shows
    /// every second frame however it is sized, and the overlay's `display`
    /// line is the place that says so. LX-03 measured exactly that on
    /// the-brain and put it down to the monitor; it was the DisplayPort
    /// cable, which could not carry 4K at 60 Hz, and the same panel runs
    /// at 60 on a good one (LX-05).
    pub fullscreen: bool,
    /// Where each stream's picture goes, and what else the layout has
    /// room for (MV-01). `None` is the grid the viewer has always drawn,
    /// with one cell per stream and no cell for anything else.
    ///
    /// Supplying one also changes the chrome: a layout is a set of named
    /// places, so the labels and the no-signal cards are drawn **in their
    /// own tile** rather than stacked in the middle of the window. That is
    /// right for a multiviewer and wrong for a one-stream viewer, which is
    /// why it follows the layout instead of being its own flag.
    pub composition: Option<Composition>,
    /// What to call the window. `None` is the dev viewer's own title.
    pub title: Option<String>,
    /// The desktop identity the window claims (LX-05): the Wayland
    /// `app_id`, and the class half of X11's `WM_CLASS`. `None` is LunaLux
    /// Viewer's own, [`VIEWER_APP_ID`].
    ///
    /// It is how a Linux desktop knows whose window this is. GNOME matches
    /// it against the name of an installed `.desktop` file to put the right
    /// icon in the dock and the window switcher, so a window that claims
    /// nothing shows a generic cog — the one place the cat icon a Mac
    /// operator sees in the Dock would otherwise go missing. The launchers
    /// and icons it names are installed by `scripts/linux-dev-update.sh`
    /// from `scripts/assets/linux/`.
    ///
    /// Ignored on macOS, where a window's icon is its `.app` bundle's.
    pub app_id: Option<String>,
    /// Called once, on this thread, just before the event loop starts —
    /// with the handle that patches this window while it runs.
    ///
    /// A callback rather than a return value because [`run`] does not
    /// return until the window closes, and a multiviewer needs the handle
    /// while it is open. The closure should hand it to a thread and come
    /// straight back: it runs on the thread that owes the mouse an answer.
    pub on_start: Option<Box<dyn FnOnce(Patcher) + Send>>,
    /// Called once, on this thread, when the window's first frame has been
    /// presented — or, if it never is (a window opened minimised, a
    /// compositor that gives it nothing to draw into), [`FIRST_FRAME_PATIENCE`]
    /// after it opened (MV-26).
    ///
    /// The cue to open streams a tool held back: the renderer's GPU device
    /// and its first pipelines stall every decoder working while they come
    /// up (LX-15: ~90 ms, then ~37 ms, so 2–3 frames dropped per 4K tile at
    /// every wall's start). Like [`RunOptions::on_start`], it should hand
    /// the work to a thread and come straight back.
    pub on_first_frame: Option<Box<dyn FnOnce() + Send>>,
    /// Act as if the window's close button had been clicked, this long
    /// into the run (V-02's `--close-as-if-clicked`).
    ///
    /// Distinct from `duration` in the one way that matters, which is why
    /// it exists: `duration` is the *render* thread deciding the run is
    /// over and reporting that it has stopped, while this is the *window*
    /// thread deciding, mid-pass, exactly as a click on the X does. Those
    /// are different code paths, and V-02 was a hang in the second one
    /// that the first could never have shown.
    pub close_as_if_clicked: Option<Duration>,
    /// Where the composed wall goes as a stream of its own — one entry per
    /// re-send.
    ///
    /// Empty for every window before MV-02, and for `lunalux-multiview`
    /// with neither re-send asked for: a window that is not re-sending
    /// composes nothing and allocates nothing for it. The sinks are the
    /// tool's, because the tool owns the codec, the destination and the
    /// NMOS registration — this crate only fills the frames they hand out
    /// (app-family invariant 2, with a window as the producer).
    ///
    /// **A list rather than one, since MV-06**: the compressed 2110-22
    /// re-send and the uncompressed 2110-20 one are two independent
    /// senders that a controller routes independently, and either may run
    /// alone. Each carries its own frames, so each gets its own compose
    /// pass — the cost of the second is real, measured, and reported in
    /// the tool's panel rather than hidden.
    pub walls: Vec<Box<dyn crate::resend::WallSink>>,
    /// Let the operator rename this window from inside it (V-05): the `n`
    /// key opens a name field, and Enter hands what they typed here.
    ///
    /// `None` for every window whose name is not the operator's to change
    /// — a dev viewer on an `--sdp`, a wall named by its layout file. A
    /// viewer window is a destination with a name, and the name is edited
    /// where the operator is looking: on the window. What renaming *means*
    /// (a slot in the machine's settings, a receiver on its node) is the
    /// caller's, which is why this is a callback; the window is retitled
    /// by [`Patcher::retitle`] once the rename has actually happened.
    pub rename: Option<Box<dyn Fn(String) + Send>>,
    /// Behave as an operator's wall (MV-10, MV-17): a menu on F1 and on a
    /// MENU button top-left, ⌘, (Ctrl+,) for the tool's settings, an app
    /// menu of its own in the Mac menu bar, a pointer that hides when
    /// still, Escape that leaves fullscreen rather than quitting, and a
    /// quit that asks first while tiles are showing pictures. `None` is
    /// every window before MV-10 — a `viewer-dev` window keeps
    /// Escape-quits.
    pub wall: Option<crate::chrome::WallChrome>,
    /// Where the window opens — its top-left corner, in logical points —
    /// when the tool remembers where the operator left it (V-06). Ignored
    /// when that point is on no monitor this machine has now, so a window
    /// left on a screen since unplugged opens where the operator can see
    /// it.
    pub position: Option<(i32, i32)>,
    /// How big the window opens, inside its frame, in logical points,
    /// when the tool remembers (V-06). `None` is the size the layout asks
    /// for.
    pub size: Option<(u32, u32)>,
}

/// A window that resizes itself, so that "resizing does not disturb the
/// stream" is something a scripted run can demonstrate rather than
/// something a person has to sit and do.
///
/// It is not a mouse: dragging a window's corner puts AppKit into its own
/// tracking loop, and this does not. What it does exercise is the part
/// that was actually at risk — a surface being reconfigured on the render
/// thread while frames keep arriving, with the window thread laying out an
/// overlay against a size the surface has not caught up with yet.
struct ResizeStress {
    period: Duration,
    next: Instant,
    /// The size the window opened at; the small size is a fraction of it.
    base: (u32, u32),
    small: bool,
}

impl ResizeStress {
    /// How much smaller the small size is. Enough of a change to
    /// reconfigure and to relayout, not so much that the window vanishes
    /// off its own screen.
    const SHRINK: f64 = 0.6;

    fn due(&mut self, now: Instant) -> Option<winit::dpi::LogicalSize<u32>> {
        if now < self.next {
            return None;
        }
        self.next = now + self.period;
        self.small = !self.small;
        let scale = if self.small { Self::SHRINK } else { 1.0 };
        Some(winit::dpi::LogicalSize::new(
            ((self.base.0 as f64 * scale) as u32).max(160),
            ((self.base.1 as f64 * scale) as u32).max(90),
        ))
    }
}

/// Which of the event loop's windows something is for (V-06). Handed out
/// by whoever opens the window — [`run`] for its one window, a [`Desk`]
/// for each it opens — so a [`Patcher`] exists before its window does.
type WindowKey = u64;

/// How a thread that is not the event loop's reaches it: winit's proxy
/// for a window, or a plain channel for a headless wall (MV-14), whose
/// "event loop" is [`run_headless`]'s and has no display to be woken by.
#[derive(Clone)]
enum Proxy {
    Loop(EventLoopProxy<HostEvent>),
    Headless(std::sync::mpsc::Sender<HostEvent>),
}

impl Proxy {
    /// `Err` once the loop has gone.
    fn send_event(&self, event: HostEvent) -> Result<(), ()> {
        match self {
            Proxy::Loop(proxy) => proxy.send_event(event).map_err(|_| ()),
            Proxy::Headless(sender) => sender.send(event).map_err(|_| ()),
        }
    }
}

/// What reaches the event loop from a thread that is not it.
///
/// One event loop, many windows (V-06, MV-15): winit allows one loop per
/// process, so a process that shows several windows shows them all from
/// here, and every event that is about one of them says which.
enum HostEvent {
    /// Something for one window.
    Window(WindowKey, UserEvent),
    /// A [`Desk`] wants another window.
    Open(WindowKey, Box<PendingWindow>),
    /// A [`Desk`] is quitting: every window closes, and the loop ends.
    Quit,
    /// Something chosen in the Mac menu bar, or AppKit's own quit asking
    /// first (MV-17). The menu bar is the process's, not a window's, so
    /// this goes to whichever window is in front.
    #[cfg(target_os = "macos")]
    MenuBar(crate::chrome::MenuChoice),
}

/// What reaches one window from a thread that is not the event loop's.
enum UserEvent {
    /// A wake-up posted by the input-latency probe at this instant.
    Probe(Instant),
    /// Something the render thread wants this thread to know.
    Render(FromRender),
    /// A [`Patcher`] has a new set of streams for this window. Boxed
    /// because it is much larger than the other two and every event is as
    /// big as the biggest.
    Patch(Box<Rebind>),
    /// A [`Patcher`] has renamed this window.
    Retitle(String),
    /// A [`Patcher`] has something new for this window's empty card to
    /// say (V-05).
    Notes(Vec<String>),
    /// A [`Patcher`] wants the window in or out of fullscreen (MV-10).
    Fullscreen(bool),
    /// A [`Patcher`] has a new set of re-sends for the wall (MV-10).
    Walls(Vec<Box<dyn crate::resend::WallSink>>),
    /// A [`Patcher`] is closing the window (MV-10).
    Close,
    /// A [`Patcher`] wants the window brought to the front (V-06: a second
    /// click on Viewer's icon).
    Raise,
    /// A [`WindowHandle`] wants what the window shows, as a PNG (MV-14).
    SnapshotPng(std::sync::mpsc::Sender<Result<Vec<u8>, String>>),
}

/// A new set of streams for a window that is already open, and where they
/// go (MV-01).
pub struct Rebind {
    pub sources: RunningSources,
    pub composition: Composition,
}

/// Hands a window that is already open a different set of streams.
///
/// This exists because a multiviewer is patched while it is running, and
/// a window cannot simply be closed and reopened to take a new stream:
/// winit allows one event loop per process, so "reopen it" is not a thing
/// a second call to [`run`] could do. It is also the wrong behaviour —
/// routing one stream onto one tile should not blank the other eight.
///
/// What it does instead: a patch builds a new [`RunningSources`] over the
/// same engine, keeping every unchanged tile's own session (MV-03), and the
/// window swaps to it between two passes. The render thread keeps each
/// kept stream's tile and view — its picture, its pacer, its last frame —
/// so the tiles the patch did not touch are not disturbed on screen
/// either (MV-16). Only a patched tile waits for its first frame.
#[derive(Clone)]
pub struct Patcher {
    proxy: Proxy,
    /// Which window this patches (V-06).
    key: WindowKey,
    /// What the wall is showing right now, so a patch can be computed
    /// against it (MV-03).
    ///
    /// Held by the patch thread and updated by it — the only thread that
    /// patches — so no lock is needed and the window thread never reads
    /// it. Before MV-03 a patch needed nothing of the kind, because it
    /// built a whole new engine from the tile list alone; now it needs to
    /// know which tiles are already showing what, because those are the
    /// ones it must leave alone.
    showing: std::cell::RefCell<Arc<RunningSources>>,
}

impl Patcher {
    /// The wall as it stands. A patch is computed from this and replaces
    /// it.
    pub fn showing(&self) -> Arc<RunningSources> {
        Arc::clone(&self.showing.borrow())
    }

    /// Show these streams, in these tiles, from now on.
    ///
    /// Never blocks. Returns `false` once the window has gone, which is a
    /// caller's cue to stop rather than an error.
    pub fn patch(&self, sources: RunningSources, composition: Composition) -> bool {
        // Recorded before it is sent: the next patch is computed against
        // this one, and a send that fails means the window has gone —
        // at which point nothing will be computed again anyway.
        *self.showing.borrow_mut() = Arc::new(sources.clone());
        self.send(UserEvent::Patch(Box::new(Rebind {
            sources,
            composition,
        })))
    }

    /// A handle on the window alone — its title, its fullscreen, its
    /// re-sends, closing it — for a thread that must never patch it
    /// (MV-10: the wall's settings thread).
    ///
    /// Not a clone of this `Patcher`, because a clone keeps the set of
    /// streams it was made with alive: the window could then never let go
    /// of that set once it has been replaced, and says so in the log.
    pub fn window(&self) -> WindowHandle {
        WindowHandle {
            proxy: self.proxy.clone(),
            key: self.key,
        }
    }

    /// Call this window something else from now on — its title bar, and
    /// the name its NO SIGNAL card leads with (V-05). `false` once the
    /// window has gone.
    pub fn retitle(&self, title: &str) -> bool {
        self.send(UserEvent::Retitle(title.to_string()))
    }

    /// What this window's NO SIGNAL card says under its name, replacing
    /// whatever it said before: how it can be routed to, or why it cannot
    /// be yet (V-05). Short sentences, one per line. `false` once the
    /// window has gone.
    pub fn set_notes(&self, lines: Vec<String>) -> bool {
        self.send(UserEvent::Notes(lines))
    }

    /// Which window this is, as a [`DeskEvent`] names it (V-06).
    pub fn key(&self) -> DeskKey {
        self.key
    }

    fn send(&self, event: UserEvent) -> bool {
        self.proxy
            .send_event(HostEvent::Window(self.key, event))
            .is_ok()
    }
}

/// The window, and nothing about its streams: what a thread that must not
/// patch it may do to it (MV-10). See [`Patcher::window`].
#[derive(Clone)]
pub struct WindowHandle {
    proxy: Proxy,
    key: WindowKey,
}

impl WindowHandle {
    /// See [`Patcher::retitle`].
    pub fn retitle(&self, title: &str) -> bool {
        self.send(UserEvent::Retitle(title.to_string()))
    }

    /// Put the window in or out of fullscreen (MV-10) — what the wall's
    /// settings page does when the operator ticks the box there rather
    /// than pressing a key on the window. `false` once the window has
    /// gone.
    pub fn set_fullscreen(&self, on: bool) -> bool {
        self.send(UserEvent::Fullscreen(on))
    }

    /// Replace the wall's re-sends, all of them, with these (MV-10): an
    /// output switched on or off, or reconfigured, while the window stays
    /// up. The compositors are rebuilt on the render thread against the
    /// wall as it stands; an empty list composes nothing. `false` once the
    /// window has gone.
    ///
    /// The caller keeps whatever the replaced sinks were feeding alive
    /// until the swap has happened — the render thread may still be
    /// finishing a frame for one — and should have stopped it wanting
    /// frames first, so that the one it is replaced by is not sharing a
    /// destination with it for a frame.
    pub fn set_walls(&self, walls: Vec<Box<dyn crate::resend::WallSink>>) -> bool {
        self.send(UserEvent::Walls(walls))
    }

    /// Close the window, exactly as the operator closing it does but
    /// without asking (MV-10: a wall restarting itself to take a setting
    /// that only applies when it opens). `false` once it has gone.
    pub fn close(&self) -> bool {
        self.send(UserEvent::Close)
    }

    /// Bring the window to the front (V-06: Viewer's icon clicked while
    /// Viewer is already running). `false` once it has gone.
    pub fn raise(&self) -> bool {
        self.send(UserEvent::Raise)
    }

    /// What the window shows — its pictures, labels and NO SIGNAL cards —
    /// as a PNG, drawn on the render thread's next pass (MV-14). How a
    /// wall's page shows the operator the wall, and the only way to see a
    /// headless one. `None` once the window has gone; the receiver answers
    /// within a pass or two, or is dropped if the window closes first.
    pub fn snapshot(&self) -> Option<std::sync::mpsc::Receiver<Result<Vec<u8>, String>>> {
        let (reply, answer) = std::sync::mpsc::channel();
        self.send(UserEvent::SnapshotPng(reply)).then_some(answer)
    }

    /// Which window this is, as a [`DeskEvent`] names it (V-06).
    pub fn key(&self) -> DeskKey {
        self.key
    }

    fn send(&self, event: UserEvent) -> bool {
        self.proxy
            .send_event(HostEvent::Window(self.key, event))
            .is_ok()
    }
}

/// Run the viewer until the window closes, or until `options.duration`
/// elapses if one is given. Returns each stream's final counters and its
/// pacer's.
///
/// One window, and the loop ends with it: every caller before V-06, and
/// still every window that is not LunaLux Viewer's. [`run_desk`] is the
/// same loop hosting many.
pub fn run(sources: RunningSources, mut options: RunOptions) -> Result<RunReport, String> {
    // A wall takes ⌘Q itself (MV-10), so that quitting a wall with pictures
    // on it can ask first. winit's default menu binds ⌘Q to `terminate:`,
    // which ends the process from inside AppKit with no chance to ask and
    // none to take the tiles off the node — so a wall goes without it.
    let event_loop = event_loop(options.wall.is_some())?;
    let proxy = Proxy::Loop(event_loop.create_proxy());
    let (retire, retirement) = retirement()?;
    let on_start = options.on_start.take();
    let app_id = options
        .app_id
        .clone()
        .unwrap_or_else(|| VIEWER_APP_ID.to_string());
    // No streams is a legal window (MV-01's review): a multiviewer whose
    // tiles are all empty draws its layout's no-signal cards and waits to
    // be routed to — and, since MV-02, re-sends the honest empty wall
    // while it waits. What used to happen instead was a refusal, which
    // made "every tile empty" the one wall state this tool could not show.
    let viewer = Viewer::new(
        ONLY_WINDOW,
        sources,
        options,
        proxy.clone(),
        retire.clone(),
        false,
    );
    if let Some(on_start) = on_start {
        on_start(viewer.patcher());
    }
    let mut host = Host::new(proxy, retire, app_id, None);
    host.waiting.push(viewer);
    let outcome = event_loop
        .run_app(&mut host)
        .map_err(|e| format!("the event loop stopped: {e}"));
    let startup_error = host.startup_error.take();
    let finished = host.done.pop();
    // The whole host goes before the join: it holds the last sender on
    // the retirement channel, and that thread's loop ends when the channel
    // closes. The wait is bounded by one shutdown, which is the same wait
    // the teardown below would have done anyway.
    let final_report = finished.and_then(|mut viewer| viewer.final_report.take());
    drop(host);
    let _ = retirement.join();
    outcome?;

    if let Some(error) = startup_error {
        return Err(error);
    }
    // Every path that stops the loop (`Viewer::finish`) already built
    // this; the fallback is only for the startup-error exit above, which
    // returns before reaching here, and is otherwise dead but harmless.
    Ok(final_report.unwrap_or_default())
}

/// [`run`] with no window (MV-14): the same wall — its render thread, its
/// outputs, its patches, its words, its snapshots — on a machine with no
/// display. Returns the same report when the wall is closed: through a
/// [`WindowHandle::close`], or `options.duration` running out.
///
/// No winit at all, because winit cannot start without a display: this
/// thread is the event loop instead, and every [`Patcher`] and
/// [`WindowHandle`] reaches it down a channel. Everything a window would
/// do on this thread is done the same way here, by the same code, except
/// what only a window can do (input, fullscreen, the pointer, a title),
/// which a headless wall has no use for. The render thread composes at its
/// outputs' rate rather than a display's, since there is no vsync to
/// present at.
///
/// Options that only mean something on screen — `fullscreen`, `position`,
/// `resize_stress`, `measure_input_latency`, `close_as_if_clicked` — are
/// accepted and do nothing. `size` is the snapshot's raster
/// ([`HEADLESS_PICTURE`] when `None`).
pub fn run_headless(sources: RunningSources, mut options: RunOptions) -> Result<RunReport, String> {
    let (events, inbox) = std::sync::mpsc::channel::<HostEvent>();
    let (retire, retirement) = retirement()?;
    let on_start = options.on_start.take();
    options.measure_input_latency = false;
    options.resize_stress = None;
    options.close_as_if_clicked = None;
    let mut viewer = Viewer::new(
        ONLY_WINDOW,
        sources,
        options,
        Proxy::Headless(events),
        retire,
        false,
    );
    if let Some(on_start) = on_start {
        on_start(viewer.patcher());
    }
    if let Err(error) = viewer.open_headless() {
        viewer.finish();
        drop(viewer);
        let _ = retirement.join();
        return Err(error);
    }
    while !viewer.finished {
        let now = Instant::now();
        // The same housekeeping a window's loop does between events, and
        // the same answer to when it next wants waking. `None` only once
        // the render thread has been collected, so a short nap is enough.
        let wake = viewer
            .about_to_wait(now)
            .unwrap_or(now + OVERLAY_FALLBACK_INTERVAL);
        if viewer.finished {
            break;
        }
        match inbox.recv_timeout(wake.saturating_duration_since(now)) {
            Ok(HostEvent::Window(_, event)) => viewer.user_event(event),
            Ok(HostEvent::Quit) => viewer.begin_shutdown(),
            // One wall, never a desk, and no menu bar to choose from.
            Ok(HostEvent::Open(_, pending)) => drop(pending),
            #[cfg(target_os = "macos")]
            Ok(HostEvent::MenuBar(_)) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            // The viewer holds a sender itself, so the channel cannot
            // close under it; were it to, nothing could reach the wall
            // again, and the only thing left to do is close it.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => viewer.begin_shutdown(),
        }
    }
    let final_report = viewer.final_report.take();
    drop(viewer);
    let _ = retirement.join();
    Ok(final_report.unwrap_or_default())
}

/// The key [`run`]'s one window goes by.
const ONLY_WINDOW: WindowKey = 0;

/// A window's name for itself in a [`Desk`] (V-06): what a [`DeskEvent`]
/// says it is about, and what [`Patcher::key`] answers.
pub type DeskKey = WindowKey;

/// What happened to a [`Desk`]'s windows that its tool has to know
/// about (V-06). Handed to [`DeskOptions::on_event`] on the window
/// thread, so the tool passes it to a thread of its own and returns.
#[derive(Debug, Clone, PartialEq)]
pub enum DeskEvent {
    /// The operator closed this window — its close button, ⌘W, a menu —
    /// and the others stay open. Not said for the windows a quit closes.
    Closed(DeskKey),
    /// The window moved, to this top-left corner in logical points.
    Moved { window: DeskKey, x: i32, y: i32 },
    /// The window is now this size inside its frame, in logical points.
    Resized {
        window: DeskKey,
        width: u32,
        height: u32,
    },
    /// The window could not open. It is not on the desk.
    Failed { window: DeskKey, error: String },
    /// The operator quit: every window is closing, and [`run_desk`]
    /// returns once they have.
    Quitting,
}

/// How a [`Desk`] runs.
pub struct DeskOptions {
    /// See [`RunOptions::app_id`]; one for the whole desk.
    pub app_id: Option<String>,
    /// Called once, on this thread, before the loop starts: open the first
    /// windows here, and hand the [`Desk`] to whichever thread opens more.
    pub on_start: Box<dyn FnOnce(Desk) + Send>,
    /// See [`DeskEvent`].
    pub on_event: Box<dyn Fn(DeskEvent) + Send>,
}

/// Opens windows on a running [`run_desk`] loop, from any thread (V-06).
///
/// **One event loop, many windows** — MV-15's design, which V-06 absorbs:
/// LunaLux Viewer's windows are each separately draggable, named and
/// routable, and all of them are one process, so every stream they show
/// rides one engine and one capture tap (M4-14: three 1080p60 streams in
/// three processes damaged 85 % of frames; in one, 0.9 %). A window here is
/// exactly the window [`run`] opens — the same render thread, chrome and
/// patching — and only the lifecycle differs: a window closing closes that
/// window, and the loop ends when the operator quits or the last window
/// goes.
#[derive(Clone)]
pub struct Desk {
    proxy: Proxy,
    next: Arc<std::sync::atomic::AtomicU64>,
}

impl Desk {
    /// Open a window showing `sources`, and return the handle that patches
    /// it — at once, before the window is on screen (a patch sent now is
    /// applied when it is). `None` once the desk has ended.
    ///
    /// Every set of streams a desk shows must be a snapshot of **one**
    /// engine opened with room to grow (`source::start_growable`, then
    /// [`RunningSources::patch`] for each window's own set): a window that
    /// closes leaves its streams on that engine rather than shutting it
    /// down, because the other windows are still receiving through it. The
    /// tool shuts the engine down after [`run_desk`] returns.
    /// [`RunOptions::on_start`] is not used here; this return value is the
    /// same handle.
    pub fn open(&self, sources: RunningSources, options: RunOptions) -> Option<Patcher> {
        let key = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let showing = Arc::new(sources.clone());
        self.proxy
            .send_event(HostEvent::Open(
                key,
                Box::new(PendingWindow { sources, options }),
            ))
            .ok()?;
        Some(Patcher {
            proxy: self.proxy.clone(),
            key,
            showing: std::cell::RefCell::new(showing),
        })
    }

    /// Close every window and end the loop, without asking. `false` if it
    /// has already ended.
    pub fn quit(&self) -> bool {
        self.proxy.send_event(HostEvent::Quit).is_ok()
    }
}

/// A window a [`Desk`] has asked for, on its way to the event loop.
struct PendingWindow {
    sources: RunningSources,
    options: RunOptions,
}

/// Run a desk of windows until the operator quits (V-06). See [`Desk`].
pub fn run_desk(options: DeskOptions) -> Result<(), String> {
    let DeskOptions {
        app_id,
        on_start,
        on_event,
    } = options;
    // Every desk window is an operator's window with a menu of its own, so
    // winit's menu — whose ⌘Q cannot ask — is off, as for a wall.
    let event_loop = event_loop(true)?;
    let proxy = Proxy::Loop(event_loop.create_proxy());
    let (retire, retirement) = retirement()?;
    let desk = Desk {
        proxy: proxy.clone(),
        next: Arc::new(std::sync::atomic::AtomicU64::new(1)),
    };
    let mut host = Host::new(
        proxy,
        retire,
        app_id.unwrap_or_else(|| VIEWER_APP_ID.to_string()),
        Some(on_event),
    );
    on_start(desk);
    let outcome = event_loop
        .run_app(&mut host)
        .map_err(|e| format!("the event loop stopped: {e}"));
    drop(host);
    let _ = retirement.join();
    outcome
}

/// The one event loop this process may have.
fn event_loop(without_default_menu: bool) -> Result<EventLoop<HostEvent>, String> {
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut builder = EventLoop::<HostEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    if without_default_menu {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(false);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = without_default_menu;
    let event_loop = builder
        .build()
        .map_err(|e| format!("creating the event loop: {e}"))?;
    // Wait, not Poll: this thread has nothing to do between events now
    // that it does not render, and a thread asleep in the run loop is a
    // thread that answers a mouse-down immediately. `about_to_wait` sets
    // the deadline that keeps the overlay ticking.
    event_loop.set_control_flow(ControlFlow::Wait);
    Ok(event_loop)
}

/// Where retired stream sets are let go of, and the thread that does it.
///
/// Here rather than on the window thread or the render thread, which is
/// V-02's rule: neither of those may wait for anything.
///
/// **It must not shut anything down** unless told to. Before MV-03 a
/// retired set *was* the old wall — its own engine, its own tap — and
/// shutting it down was the point. Now a snapshot shares the engine with
/// the wall that replaced it, and `RunningSources::shutdown` would take the
/// whole wall off the air on the first patch. The sessions whose tiles went
/// away were already stopped by `RunningSources::patch`, on the patch
/// thread, one at a time; all that is left here is to say what they
/// measured and drop the handles.
///
/// **Unless the set brought its own engine** (V-05's `orphaned`): the
/// engine it replaced has nothing left using it, and is shut down here, or
/// its tap would outlive the route that opened it. **Or its window closed
/// on a desk** (V-06's `leave`): the other windows are still receiving
/// through the engine, so this window's streams leave it and the engine
/// stays.
fn retirement() -> Result<
    (
        std::sync::mpsc::Sender<Retired>,
        std::thread::JoinHandle<()>,
    ),
    String,
> {
    let (retire_tx, retire_rx) = std::sync::mpsc::channel::<Retired>();
    let retirement = std::thread::Builder::new()
        .name("lunalux-retire".into())
        .spawn(move || {
            for Retired {
                sources,
                orphaned,
                leave,
            } in retire_rx
            {
                if orphaned {
                    sources.shutdown();
                } else if leave {
                    // An empty patch is every stream of this set leaving
                    // the shared engine, and no sound is its sound
                    // stopping. A set that cannot be patched has no shared
                    // engine: it is an engine of its own, and stops.
                    match sources.patch(&[]) {
                        Ok(left) => {
                            let _ = left.with_sound(None, false, None);
                        }
                        Err(_) => {
                            sources.shutdown();
                        }
                    }
                }
                let Some(retired) = Arc::into_inner(sources) else {
                    // Only reachable if a reference outlived the handshake
                    // that exists to prevent exactly that. Harmless now —
                    // nothing is torn down here — but still worth saying.
                    lunalux_log::say!(
                        "multiview: a retired snapshot was still in use; leaving it alone"
                    );
                    continue;
                };
                // Counters are said out loud rather than dropped: a stream
                // that was patched away still measured something, and a
                // run's evidence should not depend on which tile happened
                // to be showing at the end. Read from the stopped
                // sessions' own counters, which outlive the session.
                for stream in retired.streams() {
                    let stats = stream.stats();
                    lunalux_log::say!(
                        "multiview: {} left the wall — {} packets, {} lost, {} damaged frames",
                        stream.label(),
                        stats.packets_placed,
                        stats.packets_lost,
                        stats.frames_damaged
                    );
                }
            }
        })
        .map_err(|e| format!("starting the retirement thread: {e}"))?;
    Ok((retire_tx, retirement))
}

/// The per-stream state that outlives the window: what this display did
/// with one stream's frames, and what it decided to show when.
///
/// Kept by the render thread while there is one — it is the thread that
/// decides and records — and handed back when it stops, because these
/// counts are the run's report.
pub(crate) struct StreamView {
    /// Decides, each pass, whether a new frame goes up.
    pub pacer: DisplayPacer,
    /// The same decision for a compressed stream whose frames arrive as
    /// GPU planes (LX-09). A stream uses one pacer or the other for its
    /// whole life; the idle one's counters stay zero.
    pub gpu_pacer: DisplayPacer<lunalux_stream::GpuVideoFrame>,
    pub stats: ViewStats,
    /// What the last render pass judged, and so drew (MV-23).
    pub signal: crate::viewstats::SignalState,
}

impl StreamView {
    pub(crate) fn new(frame_rate: lunalux_sdp::model::Rational) -> Self {
        let mut stats = ViewStats::new();
        stats.set_declared_rate(frame_rate);
        Self {
            pacer: DisplayPacer::new(frame_rate),
            gpu_pacer: DisplayPacer::new(frame_rate),
            stats,
            signal: crate::viewstats::SignalState::NeverSeen,
        }
    }

    /// What the pacer this stream uses has done. The sum of both, which is
    /// the one in use: the other has done nothing.
    /// The session keeps one frame in `stride` (MV-20): the pacers
    /// schedule a frame every `stride` periods, and the counters do not
    /// call the frames in between missing.
    pub(crate) fn set_frame_stride(&mut self, stride: u32) {
        self.pacer.set_frame_stride(stride);
        self.gpu_pacer.set_frame_stride(stride);
        self.stats.set_frame_stride(stride);
    }

    pub(crate) fn pacing(&self) -> PacingStats {
        let (a, b) = (self.pacer.stats(), self.gpu_pacer.stats());
        PacingStats {
            frames_shown: a.frames_shown + b.frames_shown,
            frames_repeated: a.frames_repeated + b.frames_repeated,
            frames_skipped_pacing: a.frames_skipped_pacing + b.frames_skipped_pacing,
            schedule_resyncs: a.schedule_resyncs + b.schedule_resyncs,
        }
    }
}

/// One stream's numbers as the overlay is about to say them: published by
/// the render thread at the end of each pass, read by the window thread
/// when it lays the overlay out.
///
/// The session snapshot travels with the rest rather than being read again
/// here, so that the estimate the display paced against and the estimate
/// the overlay reports are the same estimate — otherwise the picture and
/// the numbers explaining it drift apart by however far the two threads
/// happen to be from each other.
#[derive(Debug, Default, Clone)]
pub(crate) struct StreamDisplay {
    pub session: SessionStatsSnapshot,
    pub stats: ViewStats,
    pub pacing: PacingStats,
    /// What the render thread judged at the pass it published this from,
    /// and so what that pass drew (MV-23): a picture only when Live. The
    /// words go by this rather than judging again at the window thread's
    /// own moment, so NO SIGNAL and a black tile are one decision.
    pub signal: crate::viewstats::SignalState,
}

/// The window and everything that reads input for it — all of it on the
/// thread winit runs on, and none of it shared with the render thread.
///
/// `egui_winit::State` in particular stays here: it owns the clipboard and
/// the IME, both of which are the main thread's business on macOS.
struct WindowUi {
    window: Arc<Window>,
    egui_context: egui::Context,
    egui_state: egui_winit::State,
}

/// A headless wall's stand-in for [`WindowUi`] (MV-14): no window and no
/// input, only a screen of a fixed size for the overlay to be laid out on
/// — what a snapshot of the wall shows.
struct HeadlessUi {
    egui_context: egui::Context,
    /// In pixels, at one pixel a point.
    size: (u32, u32),
}

impl HeadlessUi {
    /// A pass's input: the screen, and nothing anybody did on it.
    fn raw_input(&self) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(self.size.0 as f32, self.size.1 as f32),
            )),
            ..Default::default()
        }
    }
}

/// What a headless wall's snapshot is drawn at (MV-14) when nothing says
/// otherwise: a broadcast raster, rather than a window's size on a screen
/// the machine does not have.
pub const HEADLESS_PICTURE: (u32, u32) = (1920, 1080);

struct Viewer {
    /// How the render thread and the input-latency probe reach this
    /// thread. Made before the loop runs, because an `ActiveEventLoop`
    /// cannot hand one out.
    proxy: Proxy,
    /// Which of the loop's windows this is (V-06).
    key: WindowKey,
    /// Whether this window is one of a [`Desk`]'s (V-06): its streams are a
    /// snapshot of an engine other windows share, so closing it leaves
    /// them rather than shutting the engine down, and quitting is the
    /// desk's rather than this window's.
    desk: bool,
    /// Set once teardown has run and the window has gone; the host takes
    /// it off the desk (or ends the loop, for [`run`]'s one window).
    finished: bool,
    /// What this window has asked of the desk since the host last looked.
    asks: Vec<Ask>,
    /// Where the window opens and how big, when the tool remembers
    /// (V-06). Logical points.
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
    /// The quit prompt's words, when the desk rather than this window is
    /// what would quit (V-06); `None` is the wall's own.
    quit_lines: Option<Vec<String>>,
    /// Whether the Mac menu bar should be brought up to date now, rather
    /// than at its next look.
    bar_dirty: bool,
    /// `Option` only so it can be taken and shut down cleanly at the end;
    /// it is `Some` for the whole run.
    sources: Option<Arc<RunningSources>>,
    /// V-01: whose destination this window is, for the no-signal card.
    who: WindowIdentity,
    /// Where each stream's picture goes (MV-01).
    composition: Arc<Composition>,
    /// Whether to draw the labels and no-signal cards tile by tile rather
    /// than stacked in the middle of the window. Set when the caller
    /// supplied a layout; see [`RunOptions::composition`].
    tile_chrome: bool,
    /// What the window is called, when the caller wanted something other
    /// than the dev viewer's own title.
    title: Option<String>,
    /// The desktop identity the window claims; see [`RunOptions::app_id`].
    /// Only read on Linux.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    app_id: String,
    /// The set of streams the render thread has been asked to stop using,
    /// held until it confirms it has ([`FromRender::Rebound`]) so that
    /// this thread — which then holds the only reference — can hand it to
    /// [`Viewer::retire`] rather than shut it down here.
    retiring: Option<Arc<RunningSources>>,
    /// A patch that arrived while the previous one was still being
    /// applied. One slot, not a queue: patches are desired state, so the
    /// newest is the only one worth keeping.
    pending_patch: Option<Box<Rebind>>,
    /// Where retired stream sets go to be shut down — off this thread,
    /// because stopping N sessions joins N receive threads.
    retire: std::sync::mpsc::Sender<Retired>,
    /// One per stream, parallel to `sources.streams()`. Empty while the
    /// render thread has them; taken back by [`Viewer::shutdown`].
    views: Vec<StreamView>,
    /// What the render thread last published for the overlay to say.
    display: Arc<Mutex<Vec<StreamDisplay>>>,
    /// The same for each difference tile (MV-12).
    differences: Arc<Mutex<Vec<crate::difference::DifferenceDisplay>>>,
    /// The render thread's last second of GPU time by stage (MV-19), for
    /// the wall's debug block.
    gpu_budget: Arc<Mutex<Option<crate::gpu_timing::GpuBudget>>>,
    window: Option<WindowUi>,
    /// The headless wall's screen (MV-14), in place of `window`.
    headless: Option<HeadlessUi>,
    render: Option<RenderThread>,
    show_overlay: bool,
    /// When to close on our own, for a scripted run. Handed to the render
    /// thread, which is the one running a clock every pass.
    deadline: Option<Instant>,
    /// A pending `--snapshot` request, if one was asked for. Handed over
    /// with everything else the render thread needs.
    snapshot: Option<Snapshot>,
    /// The re-send sinks, held until there is a device to build the
    /// compositors against and then handed to the render thread. Taken, so
    /// a window reopened in one process cannot hand the same senders out
    /// twice.
    walls: Vec<Box<dyn crate::resend::WallSink>>,
    /// Whether the render thread has asked for an overlay since the last
    /// one was sent. Coalesced rather than acted on immediately: a thread
    /// that fell behind should catch up with one overlay, not with the
    /// backlog of every wake-up it missed.
    overlay_due: bool,
    /// The fallback deadline of [`OVERLAY_FALLBACK_INTERVAL`].
    next_overlay: Instant,
    /// How often `--resize-stress` should resize the window, if it was
    /// asked for. Kept until there is a window to know the size of.
    resize_stress_period: Option<Duration>,
    resize_stress: Option<ResizeStress>,
    /// Open borderless-fullscreen on the monitor the window lands on.
    fullscreen: bool,
    /// P-02: what the window's own responsiveness measured, when asked.
    input_latency: Option<InputLatency>,
    /// The thread posting the wake-ups that measurement is made of. Held
    /// so it stops when the run does.
    probe: Option<Probe>,
    /// When to close as if the X had been clicked, for the test that
    /// drives V-02's path without a person or an accessibility API to
    /// click with (`--close-as-if-clicked`).
    close_at: Option<Instant>,
    /// Set by [`Viewer::begin_shutdown`] when the render thread has been
    /// asked to stop: when to give up on it and close the window anyway.
    /// `None` means either nothing has asked to stop yet, or the teardown
    /// has already run.
    stop_by: Option<Instant>,
    /// [`RunOptions::on_first_frame`], until it has been called (MV-26).
    on_first_frame: Option<Box<dyn FnOnce() + Send>>,
    /// When it is called anyway, if no frame has been presented by then.
    first_frame_by: Option<Instant>,
    /// Set by [`Viewer::shutdown`] once teardown has actually run. `run`
    /// returns this rather than computing it fresh, so the report always
    /// reflects sessions that were stopped before the window's egui/wgpu
    /// state was dropped, never the other way around.
    final_report: Option<RunReport>,
    /// What the empty card says under the window's name ([`Patcher::set_notes`]).
    notes: Vec<String>,
    /// Where a rename typed into the window goes ([`RunOptions::rename`]).
    rename: Option<Box<dyn Fn(String) + Send>>,
    /// The name field, while it is open: what has been typed so far.
    naming: Option<Naming>,
    /// The operator's wall, when this window is one (MV-10).
    wall: Option<crate::chrome::WallUi>,
    /// Which modifier keys are down, for ⌘Q and ⌘, — winit reports them
    /// as their own event rather than on each key.
    modifiers: winit::keyboard::ModifiersState,
    /// The rasters the wall is being re-sent at, so its words can be laid
    /// out at each (MV-09). Empty when nothing is re-sent.
    wall_rasters: Vec<(u32, u32)>,
    /// The context the wall's words are laid out in — its own, because its
    /// screen is a re-send's raster, not this window.
    wall_words: egui::Context,
}

/// A stream set on its way to the retirement thread, and whether its
/// engine has to be shut down there (see [`run`]).
struct Retired {
    sources: Arc<RunningSources>,
    orphaned: bool,
    /// The set's streams leave the shared engine (V-06: a desk window
    /// closed).
    leave: bool,
}

/// Something a desk window asks of the desk, which only the host can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// Quit — asking first if any window is showing a picture.
    Quit,
    /// Quit, already asked.
    QuitNow,
    /// Close this window only (⌘W, or its close button while others are
    /// open).
    Close,
}

impl Viewer {
    /// One window's state, before it is open: everything [`RunOptions`]
    /// says about it, and the streams it starts with.
    fn new(
        key: WindowKey,
        sources: RunningSources,
        options: RunOptions,
        proxy: Proxy,
        retire: std::sync::mpsc::Sender<Retired>,
        desk: bool,
    ) -> Self {
        let RunOptions {
            duration,
            snapshot,
            who,
            measure_input_latency,
            resize_stress,
            fullscreen,
            composition,
            title,
            app_id,
            on_start: _,
            on_first_frame,
            close_as_if_clicked,
            walls,
            rename,
            wall,
            position,
            size,
        } = options;
        // Held behind an `Arc` because both threads read it: this one for
        // the labels and descriptions the overlay writes, the render thread
        // for the frames themselves. Unwrapped again at shutdown, once the
        // render thread has been joined, so the sessions are still stopped
        // exactly once and in order.
        let sources = Arc::new(sources);
        let views: Vec<StreamView> = sources
            .streams()
            .iter()
            .map(|stream| StreamView::new(stream.frame_rate()))
            .collect();
        let display = Arc::new(Mutex::new(
            sources
                .streams()
                .iter()
                .map(|_| StreamDisplay::default())
                .collect(),
        ));
        // Started before the loop runs so the very first passes — the most
        // expensive ones, with pipelines still being built — are in the
        // measurement rather than excluded from it.
        let probe = measure_input_latency.then(|| {
            let proxy = proxy.clone();
            Probe::start(move |at| {
                proxy
                    .send_event(HostEvent::Window(key, UserEvent::Probe(at)))
                    .is_ok()
            })
        });
        // A window with no layout of its own is the grid this viewer has
        // always drawn, expressed as one: from here down there is a single
        // placement path rather than a special case.
        let streams = sources.len();
        let tile_chrome = composition.is_some();
        let composition = Arc::new(
            composition.unwrap_or_else(|| Composition::in_order(Layout::grid(streams), streams)),
        );
        let wall_rasters = rasters_of(&walls);
        Viewer {
            views,
            proxy,
            key,
            desk,
            finished: false,
            asks: Vec::new(),
            position,
            size,
            quit_lines: None,
            bar_dirty: false,
            who,
            composition,
            tile_chrome,
            title,
            app_id: app_id.unwrap_or_else(|| VIEWER_APP_ID.to_string()),
            retiring: None,
            pending_patch: None,
            retire,
            sources: Some(sources),
            display,
            differences: Arc::new(Mutex::new(Vec::new())),
            gpu_budget: Arc::new(Mutex::new(None)),
            window: None,
            headless: None,
            render: None,
            // **Hidden on a wall, shown on a viewer** (MV-01's review
            // authorised this; MV-03 takes it). The stats overlay is
            // `viewer-dev`'s, sized for a window showing one picture: on a
            // 2x2 it covers most of two tiles, which is the opposite of
            // what a multiviewer is for. `h` brings it back, and the key's
            // meaning is unchanged — only which way round it starts.
            //
            // It follows the layout rather than being its own flag, for the
            // same reason `tile_chrome` does: supplying a composition is
            // what says "this is a wall", and a wall and a viewer want
            // different chrome.
            show_overlay: !tile_chrome,
            deadline: duration.map(|d| Instant::now() + d),
            snapshot,
            overlay_due: false,
            next_overlay: Instant::now(),
            resize_stress_period: resize_stress,
            resize_stress: None,
            fullscreen,
            input_latency: measure_input_latency.then(InputLatency::new),
            probe,
            close_at: close_as_if_clicked.map(|d| Instant::now() + d),
            stop_by: None,
            on_first_frame,
            first_frame_by: None,
            final_report: None,
            walls,
            notes: Vec::new(),
            rename,
            naming: None,
            wall: wall.map(crate::chrome::WallUi::new),
            modifiers: winit::keyboard::ModifiersState::empty(),
            wall_rasters,
            wall_words: egui::Context::default(),
        }
    }

    /// The handle that patches this window.
    fn patcher(&self) -> Patcher {
        Patcher {
            proxy: self.proxy.clone(),
            key: self.key,
            showing: std::cell::RefCell::new(Arc::clone(
                self.sources
                    .as_ref()
                    .expect("a window has its sources until it closes"),
            )),
        }
    }

    /// Open the window, get a device and a surface for it, and start the
    /// render thread.
    ///
    /// Everything that must happen on the main thread happens here — a
    /// `winit` window, and the `wgpu` surface that wraps its layer — so
    /// that a failure a person can act on is still reported synchronously,
    /// as the message `run` returns.
    fn open(&mut self, event_loop: &ActiveEventLoop, title: &str) -> Result<(), String> {
        // The window opens at the size the layout asks for: one cell per
        // tile for a grid, capped to a laptop screen (MV-01 moved this
        // arithmetic onto `Composition` so a custom layout can answer too).
        let (window_width, window_height) = self
            .size
            .unwrap_or_else(|| self.composition.initial_window_size());
        let mut attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(winit::dpi::LogicalSize::new(window_width, window_height));
        // Where the operator left it (V-06), if that is still somewhere a
        // monitor shows: a window remembered on a screen that has since
        // been unplugged opens where the system puts new windows instead.
        let place_at = self
            .position
            .filter(|&(x, y)| on_a_monitor(event_loop, x, y))
            .map(|(x, y)| winit::dpi::LogicalPosition::new(x, y));
        if let Some(at) = place_at {
            attributes = attributes.with_position(at);
        }
        if self.fullscreen {
            // `None` is the borderless form: winit fills the window's
            // current monitor at whatever mode that monitor is already in.
            // The inner size above still applies if a compositor declines
            // the request, which is what keeps this a preference rather
            // than a way to get no window at all.
            attributes =
                attributes.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        // One call names the window to both display servers: winit keeps a
        // single name for the Wayland `app_id` and X11's `WM_CLASS`, and
        // either trait's setter writes it.
        #[cfg(target_os = "linux")]
        {
            use winit::platform::wayland::WindowAttributesExtWayland;
            attributes = attributes.with_name(self.app_id.as_str(), self.app_id.as_str());
        }
        // LX-12: finish the launch the desktop started. An icon click hands
        // the process a token (`XDG_ACTIVATION_TOKEN` on Wayland,
        // `DESKTOP_STARTUP_ID` on X11) and waits for the window to redeem
        // it; until one does, GNOME shows a busy cursor and keeps the
        // launch pending rather than giving the app its Dock entry. The
        // environment is only read, never cleared: other threads are
        // already running, and a token a child inherited would be one the
        // compositor has already seen used, which it ignores.
        #[cfg(target_os = "linux")]
        {
            use winit::platform::startup_notify::{
                EventLoopExtStartupNotify, WindowAttributesExtStartupNotify,
            };
            if let Some(token) = event_loop.read_token_from_env() {
                attributes = attributes.with_activation_token(token);
            }
        }
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|e| format!("creating the window: {e}"))?,
        );
        // V-07: a remembered place is the window's frame — what `Moved`
        // and `outer_position` report, and what is saved — but on a Mac
        // `with_position` places the *content*, below the title bar, so
        // every relaunch opened a title bar's height (32 pt) higher than
        // it was left. Placing the frame once the window exists puts it
        // back exactly; on X11 the two already agree, and Wayland places
        // windows itself.
        if let Some(at) = place_at {
            window.set_outer_position(at);
        }

        // The GPU start-up happens under the process's one GPU start-up
        // lock (LX-12): a codec plugin starting a decoder on another
        // thread — a route that arrived as the window opened — must not
        // create its Vulkan instance while this one is being created. On
        // the-brain that race was a segfault inside the Vulkan loader.
        let gpu_start_up = lunalux_codec_host::gpu_start_up();
        // The instance is built with the event loop's display handle
        // because GLES/Wayland needs it to present; on Metal and Vulkan it
        // is unused but harmless.
        //
        // **One instance for the process, never dropped** (C-16, MV-26).
        // The Vulkan loader loads the driver with a process's first
        // instance and unloads it with its last; on the-brain's NVIDIA
        // driver, from the 19th load only llvmpipe is listed. An instance
        // per window let a Viewer whose last window closed and reopened
        // 18 times render on llvmpipe without a word. Winit allows one
        // event loop a process, so the first window's display handle is
        // every window's.
        static INSTANCE: OnceLock<wgpu::Instance> = OnceLock::new();
        let instance = INSTANCE
            .get_or_init(|| {
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
                        event_loop.owned_display_handle(),
                    ))
                    .with_env(),
                )
            })
            .clone();
        let surface = instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("creating a surface for the window: {e}"))?;
        let gpu = GpuContext::for_surface(instance, &surface).map_err(|e| e.to_string())?;
        drop(gpu_start_up);
        lunalux_log::say!("viewer-dev: rendering on {}", gpu.describe());

        let size = window.inner_size();
        let capabilities = surface.get_capabilities(&gpu.adapter);
        let format = choose_surface_format(&capabilities);
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            // Vsync, as the brief asks: the present call is what paces the
            // render loop, and `Fifo` is the one present mode every
            // backend is required to support. It blocks the thread that
            // calls it, which is precisely why that thread is no longer
            // this one.
            present_mode: wgpu::PresentMode::Fifo,
            // `Auto` resolves to sRGB for an 8-bit format, which is the
            // right *container* description; what matters for correctness
            // is that the format itself is non-sRGB, so the hardware does
            // not re-encode the display-ready bytes on write.
            color_space: wgpu::SurfaceColorSpace::Auto,
            desired_maximum_frame_latency: 2,
            alpha_mode: capabilities.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&gpu.device, &surface_config);

        let egui_context = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_context.clone(),
            egui_context.viewport_id(),
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );

        let render = self.spawn_render(
            Some(Arc::clone(&window)),
            gpu,
            Some(surface),
            surface_config,
        )?;
        self.first_frame_by = self
            .on_first_frame
            .is_some()
            .then(|| Instant::now() + FIRST_FRAME_PATIENCE);

        self.resize_stress = self.resize_stress_period.map(|period| ResizeStress {
            period,
            next: Instant::now() + period,
            base: (window_width, window_height),
            small: false,
        });

        // The wall's settings say what the window now is, so a relaunch
        // that restored fullscreen reads back as fullscreen on its page.
        // The MENU button's first thirty seconds start now, when there is
        // a window to see it on (MV-17).
        if let Some(wall) = self.wall.as_mut() {
            wall.chrome.state.set_fullscreen(self.fullscreen);
            wall.opened_at = Instant::now();
        }
        self.bar_dirty = true;

        // Come to the front. A viewer that opens behind the terminal it
        // was launched from is occluded, which on macOS means the
        // compositor hands out no drawable at all and the window stays
        // blank until someone clicks it.
        window.focus_window();
        self.window = Some(WindowUi {
            window,
            egui_context,
            egui_state,
        });
        self.render = Some(render);
        Ok(())
    }

    /// Open the wall with no window (MV-14): a GPU device with no surface,
    /// and the render thread composing into the wall's outputs at their
    /// own rate. No display is needed, so this is what a headless box —
    /// a blade, a machine with its desktop stopped — runs.
    ///
    /// The overlay is still laid out, on a screen of
    /// [`HEADLESS_PICTURE`] (or the remembered size), because the UMDs and
    /// NO SIGNAL cards a snapshot shows are the overlay, and the words
    /// burnt into the outputs are laid out beside it.
    fn open_headless(&mut self) -> Result<(), String> {
        let gpu = GpuContext::headless().map_err(|e| e.to_string())?;
        lunalux_log::say!("viewer-dev: rendering headless on {}", gpu.describe());
        let (width, height) = self.size.unwrap_or(HEADLESS_PICTURE);
        let (width, height) = (width.max(1), height.max(1));
        // Not a surface's: what a snapshot is drawn at. The same 8-bit,
        // non-sRGB container a window's surface is chosen to be, so a
        // snapshot here is the same picture a window's would be.
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: wgpu::TextureFormat::Bgra8Unorm,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            color_space: wgpu::SurfaceColorSpace::Auto,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
        };
        let render = self.spawn_render(None, gpu, None, surface_config)?;
        // MV-26: a headless wall's tiles start after its first pass, as a
        // window's do after its first present.
        self.first_frame_by = self
            .on_first_frame
            .is_some()
            .then(|| Instant::now() + FIRST_FRAME_PATIENCE);
        if let Some(wall) = self.wall.as_mut() {
            wall.chrome.state.set_fullscreen(self.fullscreen);
            wall.opened_at = Instant::now();
        }
        self.headless = Some(HeadlessUi {
            egui_context: egui::Context::default(),
            size: (width, height),
        });
        self.render = Some(render);
        Ok(())
    }

    /// Start the render thread on this device, for a window (`window` and
    /// `surface` given) or headless (neither).
    fn spawn_render(
        &mut self,
        window: Option<Arc<Window>>,
        gpu: GpuContext,
        surface: Option<wgpu::Surface<'static>>,
        surface_config: wgpu::SurfaceConfiguration,
    ) -> Result<RenderThread, String> {
        let proxy = self.proxy.clone();
        let key = self.key;
        RenderThread::spawn(RenderSetup {
            window,
            gpu,
            surface,
            surface_config,
            sources: Arc::clone(
                self.sources
                    .as_ref()
                    .ok_or("the streams were shut down before the window opened")?,
            ),
            composition: Arc::clone(&self.composition),
            views: std::mem::take(&mut self.views),
            snapshot: self.snapshot.take(),
            deadline: self.deadline,
            display: Arc::clone(&self.display),
            differences: Arc::clone(&self.differences),
            gpu_budget: Arc::clone(&self.gpu_budget),
            chrome: self
                .wall
                .as_ref()
                .map(|wall| Arc::clone(&wall.chrome.state)),
            notify: Box::new(move |event| {
                proxy
                    .send_event(HostEvent::Window(key, UserEvent::Render(event)))
                    .is_ok()
            }),
            walls: std::mem::take(&mut self.walls),
        })
    }

    /// Lay the overlay out and hand it to the render thread.
    ///
    /// Pure CPU work — a few hundred microseconds of text — and no call in
    /// it can block on the GPU or on the other thread, which is what makes
    /// it safe to do on the thread that owes the mouse an answer.
    fn send_overlay(&mut self) {
        let Viewer {
            window,
            headless,
            render,
            display,
            differences,
            gpu_budget,
            sources,
            who,
            show_overlay,
            composition,
            tile_chrome,
            title,
            notes,
            rename,
            naming,
            wall,
            wall_rasters,
            wall_words: wall_words_ctx,
            quit_lines,
            desk,
            ..
        } = self;
        let (Some(render), Some(sources)) = (render.as_ref(), sources.as_deref()) else {
            return;
        };
        // A window's overlay is laid out against the window and what was
        // done on it; a headless wall's against a screen of its own, with
        // nothing done on it (MV-14).
        let (context, raw_input) = match (window.as_mut(), headless.as_ref()) {
            (Some(ui), _) => (
                ui.egui_context.clone(),
                ui.egui_state.take_egui_input(&ui.window),
            ),
            (None, Some(headless)) => (headless.egui_context.clone(), headless.raw_input()),
            (None, None) => return,
        };
        context.begin_pass(raw_input);
        // Cloned out from under the lock rather than held across the
        // layout: the render thread publishes into it once a pass, and
        // nothing here is worth making it wait for.
        let shown: Vec<StreamDisplay> = match display.lock() {
            Ok(published) => published.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let subtracted: Vec<crate::difference::DifferenceDisplay> = match differences.lock() {
            Ok(published) => published.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let now = Instant::now();
        // Which UMD lines the wall's page asked for (MV-18): the same for
        // the window and every raster the wall is re-sent at.
        let umd_lines = wall.as_ref().map_or(crate::labels::UmdLines::ALL, |wall| {
            wall.chrome.state.umd_lines()
        });
        // MV-31: the tiles in the wall's mix, whose UMDs carry the speaker
        // mark on the window and on the wire.
        let mixed = wall
            .as_ref()
            .map(|wall| wall.chrome.state.mixed())
            .unwrap_or_default();
        if *show_overlay {
            draw_overlay(&context, sources, &shown, now);
        }
        // The no-signal card is state, not statistics: it draws whether or
        // not the overlay is hidden, because a silent black window is the
        // exact thing V-01 exists to remove. (Live streams draw nothing.)
        //
        // A window with a layout says the same things tile by tile: a
        // multiviewer's whole job is telling an operator *which* picture
        // is missing, and a stack of four identical cards in the middle of
        // the window cannot (MV-01).
        if *tile_chrome {
            // MV-10's two switches: the UMDs, and the debug block. A window
            // that is not a wall has no switches and keeps its labels.
            let (labels, stats) = match wall.as_ref() {
                Some(wall) => (wall.chrome.state.labels(), wall.chrome.state.stats()),
                None => (true, false),
            };
            let difference_gain = wall
                .as_ref()
                .map_or(crate::chrome::DEFAULT_DIFFERENCE_GAIN, |wall| {
                    wall.chrome.state.difference_gain()
                });
            // MV-11: where the tiles' sounds are found, taken before the
            // counters' borrow below.
            let state = wall
                .as_ref()
                .filter(|_| stats)
                .map(|wall| Arc::clone(&wall.chrome.state));
            let meters = match wall.as_mut() {
                Some(wall) if stats => {
                    record_meters(&mut wall.meters, sources, &shown, now);
                    Some(&wall.meters)
                }
                _ => None,
            };
            draw_tiles(
                &context,
                sources,
                &shown,
                &subtracted,
                composition,
                who.iface.as_deref(),
                now,
                TileChrome {
                    labels,
                    umd_lines,
                    meters,
                    difference_gain,
                    mixed: &mixed,
                    sounds: state.as_deref(),
                },
            );
            // A window's own notes (V-06: a viewer window is a one-tile
            // wall): what cannot be done here and why, over the top.
            if !notes.is_empty() {
                draw_notes(&context, notes);
            }
            // MV-19: with the debug block on, what the GPU spent on this
            // window's passes in the last second, stage by stage.
            if stats {
                let budget = match gpu_budget.lock() {
                    Ok(budget) => *budget,
                    Err(poisoned) => *poisoned.into_inner(),
                };
                if let Some(budget) = budget {
                    draw_gpu_budget(&context, &budget.debug_lines());
                }
            }
        } else {
            draw_no_signal(
                &context,
                sources,
                &shown,
                &Placard {
                    name: title.as_deref(),
                    notes,
                    renamable: rename.is_some() && naming.is_none(),
                },
                who.identity.as_deref(),
                who.iface.as_deref(),
                now,
            );
        }
        if let Some(field) = naming.as_mut() {
            let heading = match field.new_window {
                Some(_) => "Name the new window",
                None => "Name this viewer",
            };
            match draw_name_field(&context, heading, &mut field.typed) {
                NameField::Editing => {}
                NameField::Cancelled => *naming = None,
                NameField::Done => {
                    let Naming { typed, new_window } = naming.take().unwrap_or_default();
                    let name = typed.trim().to_string();
                    match new_window {
                        // V-06: the new window's name goes to the tool,
                        // which makes the window.
                        Some(id) if !name.is_empty() => {
                            if let Some(wall) = wall.as_ref() {
                                wall.chrome.menu.named(&id, name);
                            }
                        }
                        Some(_) => {}
                        None => {
                            let unchanged = title.as_deref() == Some(name.as_str());
                            if let (Some(rename), false, false) =
                                (rename.as_ref(), name.is_empty(), unchanged)
                            {
                                rename(name);
                            }
                        }
                    }
                }
            }
        }
        // The wall's MENU button, its menu and its quit prompt go over
        // everything else — on a window. A headless wall (MV-14) has no
        // pointer to press them with, and its snapshot is the wall, not a
        // window's furniture.
        let windowed = window.is_some();
        if let Some(wall) = wall.as_mut().filter(|_| windowed) {
            use crate::chrome::{MenuChoice, WindowItem};
            wall.button_rect = None;
            if wall.button_shown(now) {
                let (clicked, rect) = crate::chrome::draw_menu_button(&context, wall.menu);
                wall.button_rect = Some(rect);
                if clicked {
                    wall.pending.push(MenuChoice::Window(WindowItem::Menu));
                }
            }
            wall.menu_rect = None;
            if wall.menu {
                let items = wall.chrome.menu.items();
                let header = title.as_deref().unwrap_or("LunaLux Multiview");
                let (chosen, rect) = crate::chrome::draw_menu(
                    &context,
                    header,
                    &wall.chrome.state,
                    &items,
                    wall.button_rect,
                    composition
                        .layout()
                        .tiles()
                        .iter()
                        .any(|tile| tile.is_difference()),
                    *desk,
                );
                wall.menu_rect = Some(rect);
                // A click anywhere else on the wall puts the menu away.
                let click = context.input(|input| {
                    input
                        .pointer
                        .primary_clicked()
                        .then(|| input.pointer.interact_pos())
                        .flatten()
                });
                let elsewhere = click.is_some_and(|at| {
                    crate::chrome::click_closes_menu(at, wall.menu_rect, wall.button_rect)
                });
                match chosen {
                    Some(chosen) => wall.pending.push(chosen),
                    None if elsewhere => wall.pending.push(MenuChoice::Window(WindowItem::Menu)),
                    None => {}
                }
            } else if !wall.confirm_quit && wall.chrome.state.monitoring() {
                // MV-11: with no menu open, a click on a tile chooses its
                // sound — the tool decides what that means (a second click
                // on the tile being heard silences it). A click that opens
                // the menu is the button's, not a tile's.
                let click = context.input(|input| {
                    input
                        .pointer
                        .primary_clicked()
                        .then(|| input.pointer.interact_pos())
                        .flatten()
                });
                let on_button = |at: egui::Pos2| wall.button_rect.is_some_and(|b| b.contains(at));
                if let Some(key) = click
                    .filter(|at| !on_button(*at))
                    .and_then(|at| tile_at(composition, context.viewport_rect(), at))
                {
                    wall.pending.push(MenuChoice::Tool(format!(
                        "{}{key}",
                        crate::chrome::MONITOR_CHOICE
                    )));
                }
            }
            if wall.confirm_quit {
                let name = title.as_deref().unwrap_or("this wall");
                let lines = quit_lines
                    .clone()
                    .unwrap_or_else(|| crate::chrome::quit_prompt(name, sources.len()));
                match crate::chrome::draw_quit_confirm(&context, &lines) {
                    Some(true) => {
                        wall.confirm_quit = false;
                        wall.pending.push(crate::chrome::MenuChoice::Window(
                            crate::chrome::WindowItem::QuitNow,
                        ));
                    }
                    Some(false) => wall.confirm_quit = false,
                    None => {}
                }
            }
        }
        let output = context.end_pass();
        if let Some(ui) = window.as_mut() {
            ui.egui_state
                .handle_platform_output(&ui.window, output.platform_output);
        }
        let pixels_per_point = context.pixels_per_point();
        let primitives = context.tessellate(output.shapes, pixels_per_point);
        render.send(ToRender::Overlay {
            primitives,
            pixels_per_point,
            // `Textures` is what makes this send safe to fail: if the
            // render thread has already stopped, the delta is dropped
            // here, and dropping one unapplied is exactly the M3-05 abort.
            textures: Textures(output.textures_delta),
        });

        // The wall's words, at each raster it is re-sent at (MV-09): the
        // same words, painter and style as the UMDs just drawn above, in
        // the wall's pixels rather than the window's points.
        if *tile_chrome {
            let mut done: Vec<(u32, u32)> = Vec::new();
            for &raster in wall_rasters.iter() {
                if done.contains(&raster) {
                    continue;
                }
                done.push(raster);
                let (primitives, textures) = wall_words(
                    wall_words_ctx,
                    raster,
                    sources,
                    &shown,
                    &subtracted,
                    composition,
                    umd_lines,
                    &mixed,
                );
                render.send(ToRender::WallWords {
                    raster,
                    primitives,
                    textures: Textures(textures),
                });
            }
        }
    }

    /// Take a new set of streams for a window that is already open.
    ///
    /// Nothing here blocks. The old set is not shut down yet — it is held
    /// in [`Viewer::retiring`] until the render thread confirms it has
    /// stopped drawing from it, because stopping sessions joins threads
    /// and this is the thread that owes the mouse an answer (V-02).
    fn apply_patch(&mut self, rebind: Box<Rebind>) {
        if self.final_report.is_some() || self.stop_by.is_some() {
            // On the way out. A patch now would install streams nothing
            // will draw and that the teardown has already walked past —
            // and on a desk, streams that joined the shared engine for it
            // and have to leave it again (V-06).
            self.discard(*rebind);
            return;
        }
        if self.retiring.is_some() {
            // The previous patch is still being applied. Keep the newest
            // and let the handshake carry it — a patch is desired state,
            // so an older one it overtook was never worth applying.
            self.pending_patch = Some(rebind);
            return;
        }
        let Some(render) = self.render.as_ref() else {
            if self.desk && self.window.is_none() {
                // A desk window that has not opened yet (V-06): this is
                // what it opens with. The set it replaces goes to the
                // retirement thread like any other.
                let Rebind {
                    sources,
                    composition,
                } = *rebind;
                self.views = sources
                    .streams()
                    .iter()
                    .map(|stream| StreamView::new(stream.frame_rate()))
                    .collect();
                self.display = Arc::new(Mutex::new(
                    sources
                        .streams()
                        .iter()
                        .map(|_| StreamDisplay::default())
                        .collect(),
                ));
                self.composition = Arc::new(composition);
                if let Some(old) = self.sources.replace(Arc::new(sources)) {
                    let _ = self.retire.send(Retired {
                        sources: old,
                        orphaned: false,
                        leave: false,
                    });
                }
                return;
            }
            // The window has not opened yet (or has gone). Dropping the
            // set here would shut it down on this thread, so it goes to
            // the retirement thread like any other.
            let orphaned = self
                .sources
                .as_ref()
                .is_none_or(|now| !now.shares_engine_with(&rebind.sources));
            let _ = self.retire.send(Retired {
                sources: Arc::new(rebind.sources),
                orphaned,
                leave: false,
            });
            return;
        };
        let Rebind {
            sources,
            composition,
        } = *rebind;
        // Fresh counters and a fresh pacer per stream: a pacer's schedule
        // is a claim about one sender's clock, and a stream that just
        // arrived is not the one that left. The render thread uses these
        // only for the streams that are new, and keeps a kept stream's own
        // (MV-16).
        let views: Vec<StreamView> = sources
            .streams()
            .iter()
            .map(|stream| StreamView::new(stream.frame_rate()))
            .collect();
        let sources = Arc::new(sources);
        let composition = Arc::new(composition);
        self.composition = Arc::clone(&composition);
        self.retiring = self.sources.replace(Arc::clone(&sources));
        render.send(ToRender::Rebind {
            sources,
            composition,
            views,
        });
        // The overlay is laid out from `self.sources`, which has just
        // changed; redraw it now rather than at the fallback interval so
        // the labels and the pictures change together.
        self.overlay_due = true;
    }

    /// A patch that arrived too late to show: dropped, and on a desk its
    /// streams leave the shared engine (V-06). Off this thread, like every
    /// other set let go of.
    fn discard(&self, rebind: Rebind) {
        if self.desk {
            let _ = self.retire.send(Retired {
                sources: Arc::new(rebind.sources),
                orphaned: false,
                leave: true,
            });
        }
    }

    /// Start closing: ask the render thread to stop, and **return to the
    /// run loop** rather than waiting for it.
    ///
    /// Every path that ends the window — the user closing it or quitting,
    /// a non-looping source running out, a `--duration` deadline — comes
    /// through here or through [`Viewer::finish`], and the host ends the
    /// loop (or, on a desk, takes the window off it) only once `finish`
    /// has run, so teardown order never depends on whatever the active
    /// event loop happens to be doing when the decision to close is made.
    ///
    /// V-02 is why this is two functions rather than one. The old single
    /// `shutdown` sent `Stop` and then joined the render thread on this
    /// thread, which hangs the app: a render thread mid-pass is inside
    /// `pre_present_notify`, and winit implements that as a synchronous
    /// dispatch *to this thread*. Joining here is therefore not a wait but
    /// a deadlock, and a deadlocked main thread is a beachball and a force
    /// quit. So this half only asks, and keeps the run loop turning —
    /// which is exactly what lets the render thread finish — and
    /// [`finish`](Self::finish) does the teardown once it reports back
    /// with [`FromRender::Stopped`].
    fn begin_shutdown(&mut self) {
        if self.final_report.is_some() {
            // Two things can decide to stop at once — the user closing the
            // window as the deadline passes. Whichever got here first did
            // the work.
            return;
        }
        let Some(render) = self.render.as_ref() else {
            // No render thread to wait for: setup failed before it
            // started, or it has already been collected.
            self.finish();
            return;
        };
        if self.stop_by.is_some() {
            // Already asked. Asking twice — the X after Escape, say —
            // must not push the deadline out.
            return;
        }
        render.request_stop();
        // The window is still up and this thread is still pumping, both on
        // purpose. `about_to_wait` closes it when the render thread
        // answers, or when this deadline passes without it.
        self.stop_by = Some(Instant::now() + STOP_GRACE);
    }

    /// The window has drawn (or given up waiting to): run
    /// [`RunOptions::on_first_frame`], once (MV-26).
    fn first_frame(&mut self) {
        self.first_frame_by = None;
        if let Some(hook) = self.on_first_frame.take() {
            hook();
        }
    }

    /// Tear down in a defined order and mark the window finished: the
    /// render thread's counters first, so nothing is still reading frames or
    /// holding the device; then the sessions, so the receive threads wind
    /// down; then the window.
    ///
    /// Reached when the render thread says [`FromRender::Stopped`] — which
    /// it sends only after letting go of the device, the surface, the
    /// window and the sessions — or, failing that, when
    /// [`STOP_GRACE`] runs out. Nothing here blocks on the render thread:
    /// its counters arrive by channel, and if they have not arrived they
    /// are abandoned rather than waited for.
    fn finish(&mut self) {
        if self.final_report.is_some() {
            self.finished = true;
            return;
        }
        self.stop_by = None;
        if let Some(render) = self.render.take() {
            match render.counters() {
                Some(views) => self.views = views,
                // Only reachable through the grace deadline: a render
                // thread that never reported back. Say so, because the
                // report that follows is missing this run's display
                // counters and the reader should know why.
                None => lunalux_log::say!(
                    "viewer-dev: the render thread did not stop within {:?}; closing the \
                     window without it, and this run's display counters are lost",
                    STOP_GRACE
                ),
            }
        }
        // Stopped before its numbers are read, so the report is of a
        // measurement that has finished rather than one still running.
        self.probe = None;

        let labels: Vec<String> = self
            .sources
            .as_ref()
            .map(|sources| {
                sources
                    .streams()
                    .iter()
                    .map(|stream| stream.label().to_string())
                    .collect()
            })
            .unwrap_or_default();
        // Shut down through the shared engine rather than by becoming the
        // sole owner of a snapshot. Since MV-03 the patch thread holds one
        // too — it is still alive at this point, because the tool drops
        // its node *after* `run` returns — so waiting to be the last
        // reference would mean never shutting down, and every session
        // would be left to the process exit.
        //
        // **Not on a desk** (V-06): the other windows are receiving through
        // the same engine. This window's streams leave it instead — on the
        // retirement thread, since leaving joins session threads — and the
        // report reads each stream's counters as they stand.
        let (sessions, coded) = match self.sources.take() {
            Some(sources) if self.desk => {
                let finals = sources.streams().iter().map(|s| s.stats()).collect();
                let coded = sources.streams().iter().map(|s| s.coded_stats()).collect();
                let _ = self.retire.send(Retired {
                    sources,
                    orphaned: false,
                    leave: true,
                });
                (finals, coded)
            }
            Some(sources) => {
                let finals = sources.shutdown();
                // Read after the stop, so these are final too: the counters
                // outlive the session that kept them.
                let coded = sources.streams().iter().map(|s| s.coded_stats()).collect();
                (finals, coded)
            }
            None => (Vec::new(), Vec::new()),
        };
        if let Some(pending) = self.pending_patch.take() {
            self.discard(*pending);
        }
        self.final_report = Some(RunReport {
            input_latency: self
                .input_latency
                .as_ref()
                .map(|latency| InputLatencyReport {
                    whole_run: latency.report(),
                    settled: latency.report_from(responsiveness::SETTLED_AFTER),
                }),
            streams: labels
                .into_iter()
                .zip(sessions)
                .zip(coded)
                .zip(&self.views)
                .map(|(((label, session), coded), view)| StreamReport {
                    label,
                    session,
                    coded,
                    pacing: view.pacing(),
                    upload: view.stats.upload(),
                })
                .collect(),
        });
        self.window = None;
        self.headless = None;
        self.finished = true;
    }
}

/// The operator's wall (MV-10): its keys, its pointer and its menu.
///
/// Kept apart from the viewer's own handling so that a window which is not
/// a wall runs exactly the code it ran before MV-10 — Escape and `q` still
/// quit a `viewer-dev` window.
impl Viewer {
    /// A window event, seen by the wall first. Returns whether the wall
    /// dealt with it, in which case the viewer's own handling is skipped.
    fn wall_event(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                false
            }
            WindowEvent::CursorMoved { position, .. } => {
                let Some(ui) = self.window.as_ref() else {
                    return false;
                };
                let point = position.to_logical::<f64>(ui.window.scale_factor());
                let Some(wall) = self.wall.as_mut() else {
                    return false;
                };
                wall.last_moved = Instant::now();
                wall.pointer = Some((point.x, point.y));
                if wall.cursor_hidden {
                    ui.window.set_cursor_visible(true);
                    wall.cursor_hidden = false;
                }
                // Laid out again now, not at the next tick: a pointer
                // heading for the top-left brings the MENU button with it.
                self.overlay_due = true;
                false
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(wall) = self.wall.as_mut() {
                    wall.pointer = None;
                }
                false
            }
            // Asking first, when there are pictures up: the red button is
            // as easy to hit by accident as ⌘Q. On a desk it closes this
            // window, and the desk decides whether that was the last one
            // (V-06).
            WindowEvent::CloseRequested => {
                if self.desk {
                    self.asks.push(Ask::Close);
                } else {
                    self.request_quit();
                }
                true
            }
            WindowEvent::KeyboardInput { event, .. } if self.naming.is_none() => {
                if !event.state.is_pressed() {
                    return false;
                }
                // ⌘ on a Mac, Ctrl elsewhere: the platform's own command key.
                let command = if cfg!(target_os = "macos") {
                    self.modifiers.super_key()
                } else {
                    self.modifiers.control_key()
                };
                let confirming = self.wall.as_ref().is_some_and(|wall| wall.confirm_quit);
                if confirming {
                    // The prompt's own buttons and keys (egui reads Enter
                    // and Escape there); nothing else acts while it is up.
                    self.overlay_due = true;
                    return true;
                }
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::F1) => self.toggle_menu(),
                    // The Mac's Settings key, and Ctrl+, elsewhere (MV-17).
                    // On a Mac the menu bar's *Settings…* answers ⌘, before
                    // the window sees it; this is every other platform, and
                    // a Mac whose menu bar could not be set up.
                    Key::Character(",") if command => self.open_settings(),
                    Key::Character("q" | "Q") if command => self.request_quit(),
                    // A new window, named first (V-06), where the tool
                    // offers one.
                    Key::Character("n" | "N") if command => self.new_window(),
                    // Close this window and keep the others (V-06).
                    Key::Character("w" | "W") if command && self.desk => {
                        self.asks.push(Ask::Close);
                    }
                    // Plain `q` quit a wall before MV-10; on a wall it now
                    // does nothing, because nothing short of the command
                    // key should take a wall off the air.
                    Key::Character("q" | "Q") => {}
                    // MV-11: a tile's number chooses its sound, `0` hears
                    // none — on a wall whose tool monitors its tiles.
                    Key::Character(key)
                        if !command
                            && self
                                .wall
                                .as_ref()
                                .is_some_and(|wall| wall.chrome.state.monitoring())
                            && number_key(key).is_some() =>
                    {
                        let choice = match number_key(key) {
                            Some(0) => Some(crate::chrome::MONITOR_NONE.to_string()),
                            Some(n) => self.composition.layout().tiles().get(n - 1).map(|tile| {
                                format!("{}{}", crate::chrome::MONITOR_CHOICE, tile.key())
                            }),
                            None => None,
                        };
                        if let (Some(choice), Some(wall)) = (choice, self.wall.as_mut()) {
                            wall.pending.push(crate::chrome::MenuChoice::Tool(choice));
                        }
                    }
                    // V-07: fullscreen is ⌘F on a Mac — ⌃⌘F, macOS's own,
                    // too, and the green button — and Super+F elsewhere.
                    // On a Mac the menu bar's *Fullscreen* answers ⌘F
                    // before the window sees it; this is ⌃⌘F, and every
                    // other platform.
                    Key::Character("f" | "F")
                        if crate::chrome::fullscreen_key(
                            self.modifiers.super_key(),
                            self.modifiers.alt_key(),
                        ) =>
                    {
                        self.toggle_fullscreen()
                    }
                    // F11 is the Linux desktop's own fullscreen key, so it
                    // stays there. Never on a Mac: it is Exposé or volume
                    // up (bench day 3).
                    Key::Named(NamedKey::F11) if !cfg!(target_os = "macos") => {
                        self.toggle_fullscreen()
                    }
                    // Escape closes the menu if it is open, and otherwise
                    // leaves fullscreen. It never quits a wall: that is the
                    // owner's "I hit escape, I think it quit".
                    Key::Named(NamedKey::Escape) => {
                        let menu_open = self.wall.as_ref().is_some_and(|wall| wall.menu);
                        if menu_open {
                            self.toggle_menu();
                        } else {
                            self.set_fullscreen(false);
                        }
                    }
                    // Everything else — `h`, `s`, `n` — is the viewer's.
                    _ => return false,
                }
                self.overlay_due = true;
                true
            }
            _ => false,
        }
    }

    /// The wall's housekeeping, once per trip round the loop: what the menu,
    /// the menu bar and the prompt asked for, and the pointer. Returns
    /// whether the window is closing.
    fn tend_wall(&mut self, now: Instant) -> bool {
        let pending = match self.wall.as_mut() {
            Some(wall) => std::mem::take(&mut wall.pending),
            None => return false,
        };
        for choice in pending {
            use crate::chrome::{MenuChoice, WindowItem};
            // V-07: the menu stays open while its switches are used, and
            // closes for what takes the operator somewhere else. (MV-17
            // closed it on every choice; the owner, bench day 3: "very
            // clunky".)
            if let Some(wall) = self.wall.as_mut() {
                if wall.menu
                    && crate::chrome::choice_closes_menu(&choice, &wall.chrome.menu.items())
                {
                    wall.menu = false;
                }
            }
            match choice {
                MenuChoice::Window(WindowItem::Menu) => self.toggle_menu(),
                // ⌘W and *Close Window*: the desk's close, which asks when
                // it is the last window (V-06). A lone wall has no such
                // line; its close is its quit.
                MenuChoice::Window(WindowItem::Close) if self.desk => {
                    self.asks.push(Ask::Close);
                }
                MenuChoice::Window(WindowItem::Close) => self.request_quit(),
                MenuChoice::Window(WindowItem::Labels) => {
                    if let Some(wall) = self.wall.as_ref() {
                        let state = &wall.chrome.state;
                        state.set_labels(!state.labels());
                    }
                }
                MenuChoice::Window(WindowItem::Stats) => {
                    if let Some(wall) = self.wall.as_ref() {
                        let state = &wall.chrome.state;
                        state.set_stats(!state.stats());
                    }
                }
                MenuChoice::Window(WindowItem::Fullscreen) => self.toggle_fullscreen(),
                MenuChoice::Window(WindowItem::DifferenceGain(gain)) => {
                    if let Some(wall) = self.wall.as_ref() {
                        wall.chrome.state.set_difference_gain(gain);
                    }
                }
                MenuChoice::Window(WindowItem::DifferencePsnr) => {
                    if let Some(wall) = self.wall.as_ref() {
                        let state = &wall.chrome.state;
                        state.set_difference_psnr(!state.difference_psnr());
                    }
                }
                MenuChoice::Window(WindowItem::Quit) => self.request_quit(),
                MenuChoice::Window(WindowItem::QuitNow) if self.desk => {
                    self.asks.push(Ask::QuitNow);
                }
                MenuChoice::Window(WindowItem::QuitNow) => {
                    self.begin_shutdown();
                    return true;
                }
                MenuChoice::Tool(id) => {
                    let new_window = self.wall.as_ref().is_some_and(|wall| {
                        wall.chrome.menu.items().iter().any(|item| {
                            item.id == id && item.kind == crate::chrome::MenuKind::NewWindow
                        })
                    });
                    if new_window {
                        self.new_window();
                    } else if let Some(wall) = self.wall.as_ref() {
                        wall.chrome.menu.choose(&id);
                    }
                }
            }
            self.overlay_due = true;
            self.bar_dirty = true;
        }

        let (Some(ui), Some(wall)) = (self.window.as_ref(), self.wall.as_mut()) else {
            return false;
        };
        let fullscreen = ui.window.fullscreen().is_some();
        let still_for = now.saturating_duration_since(wall.last_moved);
        let hide = crate::chrome::cursor_should_hide(fullscreen, wall.needs_pointer(), still_for);
        if hide != wall.cursor_hidden {
            ui.window.set_cursor_visible(!hide);
            wall.cursor_hidden = hide;
        }
        false
    }

    fn toggle_menu(&mut self) {
        if let Some(wall) = self.wall.as_mut() {
            wall.menu = !wall.menu;
            if wall.cursor_hidden {
                if let Some(ui) = self.window.as_ref() {
                    ui.window.set_cursor_visible(true);
                }
                wall.cursor_hidden = false;
            }
        }
        self.overlay_due = true;
        self.bar_dirty = true;
    }

    /// The tool's settings, as ⌘, (Ctrl+,) asks for them. A tool that
    /// offers none gets the window's menu instead, which is where
    /// everything a wall can change is.
    fn open_settings(&mut self) {
        let Some(wall) = self.wall.as_mut() else {
            return;
        };
        let items = wall.chrome.menu.items();
        match crate::chrome::settings_id(&items) {
            Some(id) => {
                wall.menu = false;
                wall.pending
                    .push(crate::chrome::MenuChoice::Tool(id.to_string()));
            }
            None => self.toggle_menu(),
        }
        self.overlay_due = true;
    }

    /// A new window, as ⌘N (Ctrl+N) and the tool's *New Window…* line ask
    /// for one (V-06): **a deliberate act that asks for a name first**, so
    /// the name field opens here and what is typed goes to the tool
    /// ([`crate::chrome::WallMenu::named`]). A tool that offers no new
    /// window has nothing to name.
    fn new_window(&mut self) {
        let Some(wall) = self.wall.as_mut() else {
            return;
        };
        let items = wall.chrome.menu.items();
        let Some(id) = crate::chrome::new_window_id(&items) else {
            return;
        };
        wall.menu = false;
        self.naming = Some(Naming {
            typed: String::new(),
            new_window: Some(id.to_string()),
        });
        self.overlay_due = true;
    }

    fn toggle_fullscreen(&mut self) {
        let on = self
            .window
            .as_ref()
            .is_some_and(|ui| ui.window.fullscreen().is_some());
        self.set_fullscreen(!on);
    }

    /// Into or out of fullscreen — borderless on the monitor the window is
    /// on, as `--fullscreen` opens it — and say so to whoever saves it.
    fn set_fullscreen(&mut self, on: bool) {
        if let Some(ui) = self.window.as_ref() {
            ui.window
                .set_fullscreen(on.then_some(winit::window::Fullscreen::Borderless(None)));
            if !on {
                // Out of fullscreen, the pointer is always there: a
                // window's pointer is the operator's, not the wall's.
                ui.window.set_cursor_visible(true);
            }
        }
        self.fullscreen = on;
        if let Some(wall) = self.wall.as_mut() {
            wall.chrome.state.set_fullscreen(on);
            if !on {
                wall.cursor_hidden = false;
            }
        }
        self.overlay_due = true;
        self.bar_dirty = true;
    }

    /// Quit — after asking, if there are pictures on the wall. On a desk
    /// the desk asks, since quitting closes every window (V-06).
    fn request_quit(&mut self) {
        if self.desk {
            self.asks.push(Ask::Quit);
            return;
        }
        let showing = self.sources.as_ref().map_or(0, |sources| sources.len());
        if showing > 0 && self.wall.is_some() {
            self.confirm_quit(None);
        } else {
            self.begin_shutdown();
        }
    }

    /// Put the quit prompt up in this window — with the desk's words, when
    /// it is the desk that would quit.
    fn confirm_quit(&mut self, lines: Option<Vec<String>>) {
        let Some(wall) = self.wall.as_mut() else {
            return;
        };
        wall.confirm_quit = true;
        wall.menu = false;
        if wall.cursor_hidden {
            if let Some(ui) = self.window.as_ref() {
                ui.window.set_cursor_visible(true);
            }
            wall.cursor_hidden = false;
        }
        self.quit_lines = lines;
        self.overlay_due = true;
    }
}

/// One window's share of the loop: what reaches it, and what it does
/// between events. The [`Host`] decides which window an event is for.
impl Viewer {
    /// What reaches this window from off the event loop's thread: a probe
    /// wake-up, whose whole content is how long it waited to get here, the
    /// render thread asking for work or saying it has stopped, and a
    /// [`Patcher`] or [`WindowHandle`] changing it.
    fn user_event(&mut self, event: UserEvent) {
        match event {
            UserEvent::Probe(posted) => {
                if let Some(latency) = self.input_latency.as_mut() {
                    latency.record(posted);
                }
            }
            UserEvent::Render(FromRender::WantOverlay) => self.overlay_due = true,
            UserEvent::Patch(rebind) => self.apply_patch(rebind),
            UserEvent::Retitle(title) => {
                if let Some(ui) = self.window.as_ref() {
                    ui.window.set_title(&title);
                }
                self.title = Some(title);
                self.overlay_due = true;
            }
            UserEvent::Notes(lines) => {
                self.notes = lines;
                self.overlay_due = true;
            }
            UserEvent::Fullscreen(on) => self.set_fullscreen(on),
            UserEvent::Close => self.begin_shutdown(),
            UserEvent::Raise => {
                if let Some(ui) = self.window.as_ref() {
                    ui.window.set_minimized(false);
                    ui.window.focus_window();
                }
            }
            UserEvent::SnapshotPng(reply) => match self.render.as_ref() {
                Some(render) => render.send(ToRender::SnapshotPng(reply)),
                None => {
                    let _ = reply.send(Err("the wall is not open".to_string()));
                }
            },
            UserEvent::Walls(sinks) => {
                // The words are laid out at whatever rasters the wall is
                // now re-sent at (MV-09).
                self.wall_rasters = rasters_of(&sinks);
                match self.render.as_ref() {
                    Some(render) => render.send(ToRender::Walls(sinks)),
                    // Not open yet: the render thread will be handed these
                    // with everything else it starts with.
                    None => self.walls = sinks,
                }
            }
            // The render thread has swapped to the new streams and let go
            // of the old ones, so this thread now holds the only reference
            // and can send them to be shut down somewhere that may block.
            UserEvent::Render(FromRender::Rebound) => {
                if let Some(retired) = self.retiring.take() {
                    let orphaned = self
                        .sources
                        .as_ref()
                        .is_none_or(|now| !now.shares_engine_with(&retired));
                    let _ = self.retire.send(Retired {
                        sources: retired,
                        orphaned,
                        leave: false,
                    });
                }
                if let Some(pending) = self.pending_patch.take() {
                    self.apply_patch(pending);
                }
            }
            // The render thread has let go of everything: teardown can
            // run, and the counters are on the channel waiting.
            UserEvent::Render(FromRender::FirstFrame) => self.first_frame(),
            UserEvent::Render(FromRender::Stopped) => self.finish(),
        }
    }

    /// What the window is called when it opens.
    fn opening_title(&self) -> String {
        let title = self
            .sources
            .as_ref()
            .map(|s| format!("LunaLux dev viewer — {}", s.description()))
            .unwrap_or_else(|| "LunaLux dev viewer".to_string());
        self.title.clone().unwrap_or(title)
    }

    /// Where the overlay cadence is decided — and the only thing this
    /// window does when it is not answering an event. Returns when it next
    /// wants waking, if it does.
    fn about_to_wait(&mut self, now: Instant) -> Option<Instant> {
        self.render.as_ref()?;
        // Closing. The window is still up only because this thread has to
        // keep pumping until the render thread is out of its pass; there
        // is no reason to lay out another overlay for it, and every reason
        // to close the moment the grace runs out.
        if let Some(stop_by) = self.stop_by {
            if now >= stop_by {
                self.finish();
                return None;
            }
            return Some(stop_by);
        }
        if self.close_at.is_some_and(|at| now >= at) {
            self.close_at = None;
            self.begin_shutdown();
            return self.stop_by;
        }
        if self.first_frame_by.is_some_and(|by| now >= by) {
            lunalux_log::say!(
                "viewer-dev: no frame presented {FIRST_FRAME_PATIENCE:?} after the window opened; \
                 starting what waited for one anyway"
            );
            self.first_frame();
        }
        if self.wall.is_some() && self.tend_wall(now) {
            return self.stop_by;
        }
        if self.overlay_due || now >= self.next_overlay {
            self.overlay_due = false;
            self.next_overlay = now + OVERLAY_FALLBACK_INTERVAL;
            self.send_overlay();
        }
        let mut wake_at = self.next_overlay;
        if let Some(at) = self.close_at {
            wake_at = wake_at.min(at);
        }
        if let Some(by) = self.first_frame_by {
            wake_at = wake_at.min(by);
        }
        if let Some(at) = self.wall.as_ref().and_then(|wall| {
            crate::chrome::cursor_hide_wake(wall.cursor_hidden, wall.last_moved, now)
        }) {
            wake_at = wake_at.min(at);
        }
        if let (Some(stress), Some(ui)) = (self.resize_stress.as_mut(), self.window.as_ref()) {
            if let Some(size) = stress.due(now) {
                // The `Resized` this produces travels the ordinary path —
                // the render thread hears about it on the same channel a
                // person dragging the corner would use.
                let _ = ui.window.request_inner_size(size);
            }
            wake_at = wake_at.min(stress.next);
        }
        Some(wake_at)
    }

    fn window_event(&mut self, event: WindowEvent) {
        let Some(ui) = self.window.as_mut() else {
            return;
        };
        // egui gets first refusal on input. Its `repaint` hint is
        // deliberately ignored: the render thread asks for an overlay once
        // per pass, and there is exactly one thing deciding that cadence.
        // Acting on the hint here would mean laying the overlay out again
        // after every event egui sees, which is work this thread owes the
        // mouse instead.
        let _ = ui.egui_state.on_window_event(&ui.window, &event);

        if self.wall.is_some() && self.wall_event(&event) {
            return;
        }

        match event {
            WindowEvent::CloseRequested => self.begin_shutdown(),
            WindowEvent::Resized(size) => {
                if let Some(render) = self.render.as_ref() {
                    render.send(ToRender::Resized {
                        width: size.width,
                        height: size.height,
                    });
                }
                // The overlay is laid out against the window's size, so a
                // resize is a reason to lay it out again now rather than
                // at the next tick.
                self.overlay_due = true;
                // Going in or out of fullscreen is a resize, whichever way
                // it was asked for — the green button on a Mac included —
                // so this is where the wall learns what it now is.
                if let (Some(ui), Some(wall)) = (self.window.as_ref(), self.wall.as_ref()) {
                    let on = ui.window.fullscreen().is_some();
                    self.fullscreen = on;
                    wall.chrome.state.set_fullscreen(on);
                    self.bar_dirty = true;
                }
            }
            // macOS asks for these while a window is being live-resized,
            // when its own tracking loop is running and `about_to_wait`
            // may not come round for a while. Nothing is drawn here — the
            // render thread has been painting throughout — but it is the
            // one chance to keep the overlay's geometry up to date.
            WindowEvent::RedrawRequested => self.overlay_due = true,
            // While the name field is open every key is typing, not a
            // command — `q` in a name must not close the window. Escape
            // is the field's own (egui reads it as "cancel").
            WindowEvent::KeyboardInput { .. } if self.naming.is_some() => {
                self.overlay_due = true;
            }
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::Escape) => self.begin_shutdown(),
                    Key::Character("q") => self.begin_shutdown(),
                    Key::Character("h") => {
                        self.show_overlay = !self.show_overlay;
                        self.overlay_due = true;
                    }
                    Key::Character("s") => {
                        if let Some(render) = self.render.as_ref() {
                            render.send(ToRender::Snapshot);
                        }
                    }
                    Key::Character("n" | "N") if self.rename.is_some() => {
                        self.naming = Some(Naming {
                            typed: self.title.clone().unwrap_or_default(),
                            new_window: None,
                        });
                        self.overlay_due = true;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Where the window is and how big, to its wall's chrome, when it is
    /// a wall and not fullscreen (V-07).
    fn report_place(&self) {
        let (Some(ui), Some(wall)) = (self.window.as_ref(), self.wall.as_ref()) else {
            return;
        };
        if ui.window.fullscreen().is_some() {
            return;
        }
        let scale = ui.window.scale_factor();
        let size = ui.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let size = size.to_logical::<u32>(scale);
        // Wayland answers "not supported": the place is then the size alone.
        let position = ui.window.outer_position().ok().map(|at| {
            let at = at.to_logical::<i32>(scale);
            (at.x, at.y)
        });
        wall.chrome.state.set_place(crate::chrome::WindowPlace {
            position,
            size: (size.width, size.height),
        });
    }

    /// Whether this window is open and staying open — not on its way out.
    fn staying(&self) -> bool {
        !self.finished && self.stop_by.is_none() && self.final_report.is_none()
    }

    /// Whether this window is showing any picture, for the quit prompt.
    fn showing(&self) -> bool {
        self.sources
            .as_ref()
            .is_some_and(|sources| !sources.is_empty())
    }
}

/// The event loop's side of every window (V-06): which window an event is
/// for, which one is in front, the Mac menu bar they share, and when the
/// loop ends.
///
/// For [`run`] there is one window and the loop ends with it, exactly as
/// before V-06. For [`run_desk`] the loop ends when the operator quits or
/// the last window closes, and each window closing on its own is said to
/// the tool as a [`DeskEvent`].
struct Host {
    proxy: Proxy,
    retire: std::sync::mpsc::Sender<Retired>,
    app_id: String,
    /// What the operator calls a desk, for its quit prompt.
    name: String,
    /// Where a desk's events go. `None` is [`run`]'s one window.
    on_event: Option<Box<dyn Fn(DeskEvent) + Send>>,
    windows: std::collections::BTreeMap<WindowKey, Viewer>,
    ids: std::collections::HashMap<WindowId, WindowKey>,
    /// Windows asked for before the loop was ready to open them.
    waiting: Vec<Viewer>,
    resumed: bool,
    /// Whether a desk has had a window on it yet: an empty desk that never
    /// had one is starting up, not finished.
    opened_any: bool,
    /// Whether a desk window has failed to open: an empty desk whose every
    /// window failed — a machine with no display — is finished too.
    failed_any: bool,
    /// [`run`]'s window, once it has closed, for its report.
    done: Vec<Viewer>,
    /// The window in front, which the menu bar speaks for.
    focused: Option<WindowKey>,
    quitting: bool,
    startup_error: Option<String>,
    /// The app menu in the Mac menu bar (MV-17) — the process's, shared by
    /// every window — once a wall window is open, and when it is next due
    /// a look at what the window in front says.
    #[cfg(target_os = "macos")]
    menu_bar: Option<crate::menubar::MenuBar>,
    #[cfg(target_os = "macos")]
    menu_bar_due: Instant,
}

impl Host {
    fn new(
        proxy: Proxy,
        retire: std::sync::mpsc::Sender<Retired>,
        app_id: String,
        on_event: Option<Box<dyn Fn(DeskEvent) + Send>>,
    ) -> Self {
        Self {
            proxy,
            retire,
            app_id,
            name: "LunaLux Viewer".to_string(),
            on_event,
            windows: std::collections::BTreeMap::new(),
            ids: std::collections::HashMap::new(),
            waiting: Vec::new(),
            resumed: false,
            opened_any: false,
            failed_any: false,
            done: Vec::new(),
            focused: None,
            quitting: false,
            startup_error: None,
            #[cfg(target_os = "macos")]
            menu_bar: None,
            #[cfg(target_os = "macos")]
            menu_bar_due: Instant::now(),
        }
    }

    fn desk(&self) -> bool {
        self.on_event.is_some()
    }

    fn say(&self, event: DeskEvent) {
        if let Some(on_event) = self.on_event.as_ref() {
            on_event(event);
        }
    }

    /// Open one window, or say why it could not open.
    fn open(&mut self, event_loop: &ActiveEventLoop, mut viewer: Viewer) {
        if self.quitting {
            viewer.finish();
            return;
        }
        if self.desk() {
            viewer.app_id = self.app_id.clone();
        }
        let key = viewer.key;
        let title = viewer.opening_title();
        match viewer.open(event_loop, &title) {
            Ok(()) => {
                if let Some(ui) = viewer.window.as_ref() {
                    self.ids.insert(ui.window.id(), key);
                }
                #[cfg(target_os = "macos")]
                if viewer.wall.is_some() && self.menu_bar.is_none() {
                    self.install_menu_bar();
                }
                self.focused = Some(key);
                self.opened_any = true;
                self.windows.insert(key, viewer);
            }
            Err(error) if self.desk() => {
                lunalux_log::say!("viewer-dev: a window could not open — {error}");
                viewer.finish();
                self.failed_any = true;
                self.say(DeskEvent::Failed { window: key, error });
            }
            Err(error) => {
                self.startup_error = Some(error);
                event_loop.exit();
            }
        }
    }

    /// What a window asked of the desk, and windows that have finished.
    /// After every event, so a window closing ends a one-window run at
    /// once.
    fn tend(&mut self, event_loop: &ActiveEventLoop) {
        let mut asks = Vec::new();
        for (key, viewer) in self.windows.iter_mut() {
            for ask in std::mem::take(&mut viewer.asks) {
                asks.push((*key, ask));
            }
        }
        for (key, ask) in asks {
            match ask {
                Ask::Close => {
                    let others = self
                        .windows
                        .iter()
                        .filter(|(k, v)| **k != key && v.staying())
                        .count();
                    if others > 0 {
                        if let Some(viewer) = self.windows.get_mut(&key) {
                            viewer.begin_shutdown();
                        }
                    } else {
                        // The last window: closing it is quitting, and
                        // asks the same way (V-06).
                        self.request_quit(key);
                    }
                }
                Ask::Quit => self.request_quit(key),
                Ask::QuitNow => self.quit(),
            }
        }

        let finished: Vec<WindowKey> = self
            .windows
            .iter()
            .filter(|(_, viewer)| viewer.finished)
            .map(|(key, _)| *key)
            .collect();
        for key in finished {
            let Some(viewer) = self.windows.remove(&key) else {
                continue;
            };
            self.ids.retain(|_, k| *k != key);
            if self.focused == Some(key) {
                self.focused = self.windows.keys().next().copied();
            }
            if self.desk() {
                if !self.quitting {
                    self.say(DeskEvent::Closed(key));
                }
            } else {
                self.done.push(viewer);
            }
        }
        self.waiting.retain(|viewer| !viewer.finished);

        if !self.desk() {
            if !self.done.is_empty() {
                event_loop.exit();
            }
            return;
        }
        let over = self.quitting || self.opened_any || self.failed_any;
        if self.windows.is_empty() && self.waiting.is_empty() && over {
            if !self.quitting {
                // The last window went some other way than a quit — a
                // tool's close, a window whose render thread died. A desk
                // with nothing on it is over.
                self.quitting = true;
                self.say(DeskEvent::Quitting);
            }
            event_loop.exit();
        }
    }

    /// Quit the desk — after asking in `from`'s window, if any window is
    /// showing a picture.
    fn request_quit(&mut self, from: WindowKey) {
        if self.quitting {
            return;
        }
        let showing = self.windows.values().filter(|v| v.showing()).count();
        let lines = crate::chrome::desk_quit_prompt(&self.name, showing);
        match self.windows.get_mut(&from) {
            Some(viewer) if showing > 0 && viewer.wall.is_some() => {
                viewer.confirm_quit(Some(lines));
            }
            _ => self.quit(),
        }
    }

    /// Close every window, without asking, and end the loop once they
    /// have gone.
    fn quit(&mut self) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        self.say(DeskEvent::Quitting);
        for viewer in self.windows.values_mut() {
            viewer.begin_shutdown();
        }
        for viewer in self.waiting.iter_mut() {
            viewer.finish();
        }
    }

    /// The window a menu-bar choice is for: the one in front.
    #[cfg(target_os = "macos")]
    fn front(&self) -> Option<WindowKey> {
        self.focused
            .filter(|key| self.windows.contains_key(key))
            .or_else(|| self.windows.keys().next().copied())
    }

    /// Put the app menu in the Mac menu bar (MV-17). Its choices, and
    /// AppKit's own quit, arrive back here as [`HostEvent::MenuBar`].
    #[cfg(target_os = "macos")]
    fn install_menu_bar(&mut self) {
        let Some(mtm) = objc2::MainThreadMarker::new() else {
            return;
        };
        let send = self.proxy.clone();
        let quit = self.proxy.clone();
        let bar = crate::menubar::MenuBar::install(
            mtm,
            Box::new(move |choice| {
                let _ = send.send_event(HostEvent::MenuBar(choice));
            }),
            Box::new(move || {
                quit.send_event(HostEvent::MenuBar(crate::chrome::MenuChoice::Window(
                    crate::chrome::WindowItem::Quit,
                )))
                .is_ok()
            }),
        );
        self.name = bar.app_name().to_string();
        self.menu_bar = Some(bar);
        self.menu_bar_due = Instant::now();
    }

    /// Bring the menu bar up to date with the window in front — at once
    /// after a choice, otherwise a few times a second, since an output can
    /// change from a settings page too.
    #[cfg(target_os = "macos")]
    fn refresh_menu_bar(&mut self, now: Instant) {
        const MENU_BAR_EVERY: Duration = Duration::from_millis(250);
        // Every window's flag is taken, not just the first one set.
        let mut dirty = false;
        for viewer in self.windows.values_mut() {
            dirty |= std::mem::take(&mut viewer.bar_dirty);
        }
        if !dirty && now < self.menu_bar_due {
            return;
        }
        let front = self.front();
        let (Some(bar), Some(viewer)) = (
            self.menu_bar.as_mut(),
            front.and_then(|key| self.windows.get(&key)),
        ) else {
            return;
        };
        let Some(wall) = viewer.wall.as_ref() else {
            return;
        };
        self.menu_bar_due = now + MENU_BAR_EVERY;
        let items = wall.chrome.menu.items();
        let menus = crate::chrome::bar_menus(
            bar.app_name(),
            &wall.chrome.state,
            wall.menu,
            &items,
            viewer.desk,
        );
        bar.show(menus);
    }

    /// Something chosen in the menu bar: the window in front's to act on,
    /// except a desk's Quit, which is the desk's.
    #[cfg(target_os = "macos")]
    fn menu_bar_choice(&mut self, choice: crate::chrome::MenuChoice) {
        use crate::chrome::{MenuChoice, WindowItem};
        let Some(key) = self.front() else {
            return;
        };
        if self.desk() && choice == MenuChoice::Window(WindowItem::Quit) {
            self.request_quit(key);
            return;
        }
        let Some(viewer) = self.windows.get_mut(&key) else {
            return;
        };
        // On the way out already: a second quit, or a click that raced the
        // teardown, has nothing left to act on.
        if viewer.staying() {
            if let Some(wall) = viewer.wall.as_mut() {
                wall.pending.push(choice);
            }
            viewer.overlay_due = true;
        }
    }
}

impl ApplicationHandler<HostEvent> for Host {
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: HostEvent) {
        match event {
            HostEvent::Window(key, event) => {
                if let Some(viewer) = self.windows.get_mut(&key) {
                    viewer.user_event(event);
                } else if let Some(viewer) = self.waiting.iter_mut().find(|v| v.key == key) {
                    viewer.user_event(event);
                } else if let UserEvent::Patch(rebind) = event {
                    // For a window that has gone: its streams leave the
                    // shared engine rather than being left joined to it.
                    if self.desk() {
                        let _ = self.retire.send(Retired {
                            sources: Arc::new(rebind.sources),
                            orphaned: false,
                            leave: true,
                        });
                    }
                }
            }
            HostEvent::Open(key, pending) => {
                let PendingWindow { sources, options } = *pending;
                let viewer = Viewer::new(
                    key,
                    sources,
                    options,
                    self.proxy.clone(),
                    self.retire.clone(),
                    true,
                );
                if self.resumed {
                    self.open(event_loop, viewer);
                } else {
                    self.waiting.push(viewer);
                }
            }
            HostEvent::Quit => self.quit(),
            #[cfg(target_os = "macos")]
            HostEvent::MenuBar(choice) => self.menu_bar_choice(choice),
        }
        self.tend(event_loop);
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.resumed {
            return;
        }
        self.resumed = true;
        for viewer in std::mem::take(&mut self.waiting) {
            self.open(event_loop, viewer);
        }
        self.tend(event_loop);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        for viewer in self.windows.values_mut() {
            if let Some(at) = viewer.about_to_wait(now) {
                wake = Some(wake.map_or(at, |w| w.min(at)));
            }
        }
        self.tend(event_loop);
        #[cfg(target_os = "macos")]
        if self.menu_bar.is_some() {
            self.refresh_menu_bar(now);
            wake = Some(wake.map_or(self.menu_bar_due, |w| w.min(self.menu_bar_due)));
        }
        event_loop.set_control_flow(match wake {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(&key) = self.ids.get(&id) else {
            return;
        };
        match &event {
            WindowEvent::Focused(true) => {
                self.focused = Some(key);
                if let Some(viewer) = self.windows.get_mut(&key) {
                    viewer.bar_dirty = true;
                }
            }
            // Where the operator put a desk window and how big they made
            // it, for the tool to remember (V-06). Not while fullscreen:
            // that is the monitor's size, not the window's.
            WindowEvent::Moved(at) if self.desk() => {
                if let Some(ui) = self.windows.get(&key).and_then(|v| v.window.as_ref()) {
                    if ui.window.fullscreen().is_none() {
                        let at = at.to_logical::<i32>(ui.window.scale_factor());
                        self.say(DeskEvent::Moved {
                            window: key,
                            x: at.x,
                            y: at.y,
                        });
                    }
                }
            }
            WindowEvent::Resized(size) if self.desk() => {
                if let Some(ui) = self.windows.get(&key).and_then(|v| v.window.as_ref()) {
                    if ui.window.fullscreen().is_none() && size.width > 0 && size.height > 0 {
                        let size = size.to_logical::<u32>(ui.window.scale_factor());
                        self.say(DeskEvent::Resized {
                            window: key,
                            width: size.width,
                            height: size.height,
                        });
                    }
                }
            }
            // V-07: a lone wall's window says where it is through its
            // chrome, for the tool to save (the-brain's wall reopened at
            // the system's size and place every time — nothing kept it).
            WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
                if let Some(viewer) = self.windows.get(&key) {
                    viewer.report_place();
                }
            }
            _ => {}
        }
        if let Some(viewer) = self.windows.get_mut(&key) {
            viewer.window_event(event);
        }
        self.tend(event_loop);
    }
}

/// Whether the logical point `(x, y)` is on a monitor this machine has
/// now — where a remembered window may open (V-06).
fn on_a_monitor(event_loop: &ActiveEventLoop, x: i32, y: i32) -> bool {
    event_loop.available_monitors().any(|monitor| {
        let scale = monitor.scale_factor();
        let at = monitor.position().to_logical::<f64>(scale);
        let size = monitor.size().to_logical::<f64>(scale);
        let (x, y) = (f64::from(x), f64::from(y));
        x >= at.x && y >= at.y && x < at.x + size.width && y < at.y + size.height
    })
}

/// The overlay itself: one block per stream, giving geometry, the three
/// rates, what the clocks are doing to each other, this viewer's own
/// drops, the damage indicator, and the session counters that say whether
/// the stream is healthy.
///
/// One stream gets the full block. Several get a compact one each — a
/// three-stream grid has room for three short blocks and not for three
/// long ones, and an overlay that runs off the bottom of the window is
/// worse than one that says less.
fn draw_overlay(
    ctx: &egui::Context,
    sources: &RunningSources,
    display: &[StreamDisplay],
    now: Instant,
) {
    let detail = sources.len() == 1;
    egui::Window::new("stream")
        .title_bar(false)
        .resizable(false)
        .anchor(egui::Align2::LEFT_TOP, [8.0, 8.0])
        .show(ctx, |ui| {
            for (index, (stream, shown)) in sources.streams().iter().zip(display).enumerate() {
                if index > 0 {
                    ui.separator();
                }
                stream_block(ui, stream, shown, now, detail);
            }
            // The second essence, under the stream it belongs to rather
            // than beside it: the skew is a fact about a *pair*, and a
            // viewer showing four streams plays one of them (M5-01b).
            if let Some(audio) = sources.audio() {
                ui.separator();
                let snapshot = audio.snapshot();
                if sources.len() > 1 {
                    ui.label(
                        egui::RichText::new(format!("audio: {}", audio.label()))
                            .small()
                            .weak(),
                    );
                }
                let verdict = snapshot.sync.within_tolerance();
                for (i, line) in snapshot.overlay_lines().into_iter().enumerate() {
                    let text = egui::RichText::new(line);
                    // Only the skew line is coloured, and only once there
                    // is a verdict: an uncoloured line means "no
                    // measurement yet", which is not the same as "fine".
                    ui.label(match (i, verdict) {
                        (0, Some(false)) => text.color(egui::Color32::from_rgb(0xE0, 0x6C, 0x4A)),
                        (0, Some(true)) => text.color(egui::Color32::from_rgb(0x7A, 0xC0, 0x84)),
                        _ => text.weak(),
                    });
                }
                if snapshot.session.has_unexplained_drops() {
                    ui.label(
                        egui::RichText::new(format!(
                            "audio: {} packets lost, {} payload errors",
                            snapshot.session.packets_lost_net(),
                            snapshot.session.payload_errors
                        ))
                        .color(egui::Color32::from_rgb(0xE0, 0x6C, 0x4A)),
                    );
                }
            }
            ui.separator();
            ui.label(
                egui::RichText::new("h hides this  ·  q or esc quits")
                    .small()
                    .weak(),
            );
        });
}

/// The chrome of a window that has a layout: a label on every tile, and
/// an honest empty where there is no picture (MV-01).
///
/// Two things are drawn per tile, and both of them are about *which* tile:
///
/// - **The label strip**, bottom-left of the tile, always. A broadcast
///   multiviewer calls this the UMD, and it is the reason the wall is
///   readable at all — an operator glancing at nine pictures needs the
///   name under the one that is wrong. It carries the tile's own name, and
///   the stream's too when a patched stream goes by a different one, so
///   "what is in PGM" and "what is PGM called" are both answered.
/// - **A card**, centred in the tile, whenever there is no picture in it.
///   A tile with a stream that has not arrived (or has stopped) gets
///   V-01's wording, unchanged, because the questions an operator has
///   about a dark tile do not depend on how many other tiles there are. A
///   tile with *nothing patched to it* gets a shorter card saying exactly
///   that: an unfed tile is an honest empty, never a frozen frame, and
///   never the same message as a stream that has failed.
#[allow(clippy::too_many_arguments)]
fn draw_tiles(
    ctx: &egui::Context,
    sources: &RunningSources,
    display: &[StreamDisplay],
    differences: &[crate::difference::DifferenceDisplay],
    composition: &Composition,
    iface: Option<&str>,
    now: Instant,
    chrome: TileChrome<'_>,
) {
    use crate::viewstats::SignalState;

    // The full window, matching what the render pass divides — not
    // `content_rect`, which would shrink away from a notch the video is
    // already being drawn behind.
    let screen = ctx.viewport_rect();
    let (width, height) = (screen.width().max(1.0), screen.height().max(1.0));
    let layout = composition.layout();

    for (index, tile) in layout.tiles().iter().enumerate() {
        // The layout divides the window in whatever unit it is handed;
        // egui works in points, so it gets points and the render pass gets
        // physical pixels, and the two agree because the fractions do.
        let (x, y, w, h) = layout.cell(index, width as u32, height as u32);
        if w < 1.0 || h < 1.0 {
            continue;
        }
        let rect = egui::Rect::from_min_size(
            egui::pos2(screen.min.x + x, screen.min.y + y),
            egui::vec2(w, h),
        );
        // MV-12: a difference tile has no stream; what it says is its
        // own, and its name is its UMD like any tile's.
        if tile.is_difference() {
            let shown = differences.iter().find(|shown| shown.tile == index);
            match difference_lines(composition, sources, index, shown) {
                Some(lines) => draw_tile_card(ctx, index, rect, w, &lines),
                None => {
                    if let Some(shown) = shown {
                        draw_difference_readout(ctx, index, rect, w, shown, chrome.difference_gain);
                    }
                }
            }
            if chrome.labels {
                let umd = crate::labels::Umd::of(tile.label(), None);
                crate::labels::paint_umd(
                    &ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Background,
                        egui::Id::new("tile-umds"),
                    )),
                    rect,
                    &umd,
                    crate::labels::UmdStyle::for_cell(rect.height(), UMD_FLOOR_POINTS),
                    chrome.umd_lines,
                );
            }
            continue;
        }
        let stream = composition
            .stream_in_tile(index)
            .and_then(|s| Some((sources.streams().get(s)?, display.get(s)?)));

        // MV-23: what the render pass judged, and so drew — a picture only
        // when Live. Every other state is a black tile saying NO SIGNAL.
        let state = stream.map(|(_, shown)| shown.signal);
        // MV-16: a stream smaller than its description gives the reason.
        // Its frames are withheld, so its picture went black on the
        // display's clock like any stream whose frames stopped.
        let mismatch = stream.and_then(|(_, shown)| shown.session.raster_mismatch);
        // N-31: two senders on one group, live or not.
        let two = stream.and_then(|(_, shown)| shown.session.two_senders);
        let card = match (stream, state) {
            (Some((stream, _)), _) if two.is_some() => {
                two.map(|pair| two_senders_lines(stream.label(), pair, stream.description()))
            }
            // Nothing is routed here: NO SIGNAL, drawn by the painter the
            // wire's is (MV-09), so the window and an SDI monitor show the
            // same thing. The tile's name is its UMD's, bottom-left. The
            // cards below are for a *routed* stream that is not arriving,
            // where the window has more to say than the wire does.
            (None, _) => {
                crate::labels::paint_no_signal(
                    &ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Background,
                        egui::Id::new("tile-umds"),
                    )),
                    rect,
                    crate::labels::UmdStyle::for_cell(rect.height(), UMD_FLOOR_POINTS),
                );
                None
            }
            (Some(_), Some(SignalState::Live)) => None,
            (Some((stream, _)), _) if mismatch.is_some() => Some(raster_mismatch_lines(
                stream.label(),
                mismatch.unwrap_or_default(),
                stream.description(),
                iface,
            )),
            (Some((stream, shown)), Some(state)) => Some(no_signal_lines(
                stream.label(),
                stream.description(),
                iface,
                state,
                now.saturating_duration_since(shown.stats.started()),
                shown
                    .stats
                    .last_frame_at()
                    .map(|at| now.saturating_duration_since(at)),
                shown.session.packets_placed,
                stream.link().and_then(|link| link.note()),
            )),
            _ => None,
        };

        if let Some(lines) = card {
            draw_tile_card(ctx, index, rect, w, &lines);
        }

        // MV-10's debug block: where the tile's stream comes from, and how
        // it has been lately. Top-left, where the UMD is not.
        if let (Some(meters), Some((stream, shown))) = (chrome.meters, stream) {
            let (destination, origin) = crate::chrome::source_endpoint(stream.spec());
            let mut lines = crate::chrome::debug_lines(
                destination.as_deref(),
                origin.as_deref(),
                meters.window(stream.description()),
                stream.is_coded(),
            );
            // V-06: the raster sent, and the pixels there are to show it.
            let pixels = ctx.pixels_per_point();
            lines.push(crate::chrome::raster_line(
                shown.stats.geometry(),
                ((w * pixels).round() as u32, (h * pixels).round() as u32),
            ));
            // MV-20: at half rate, say so — a 30 fps picture is the rate,
            // not a fault.
            lines.extend(crate::chrome::rate_line(
                shown.session.frame_stride,
                shown.stats.stream_fps(),
            ));
            egui::Area::new(egui::Id::new(("tile-debug", index)))
                .fixed_pos(egui::pos2(rect.min.x + 4.0, rect.min.y + 4.0))
                .pivot(egui::Align2::LEFT_TOP)
                .constrain_to(rect)
                .show(ctx, |ui| {
                    ui.set_max_width((w - 8.0).max(40.0));
                    egui::Frame::NONE
                        .fill(egui::Color32::from_black_alpha(0xC0))
                        .inner_margin(egui::Margin::symmetric(5, 3))
                        .corner_radius(3.0)
                        .show(ui, |ui| {
                            for line in &lines {
                                ui.label(
                                    egui::RichText::new(line.as_str())
                                        .monospace()
                                        .size(11.0)
                                        .color(egui::Color32::from_gray(0xE0)),
                                );
                            }
                        });
                });
        }

        // MV-11: the tile's sound, metered, top-right — with the debug
        // block, and whether or not it has a picture.
        if let Some(sound) = chrome.sounds.and_then(|state| state.sound(tile.key())) {
            crate::chrome::draw_sound_meter(
                ctx,
                index,
                rect,
                &sound.levels(),
                chrome.mixed.get(tile.key()).copied().unwrap_or(0),
            );
        }

        // MV-11: a tile being heard keeps its speaker mark with the words
        // switched off — which tiles are on the sound output is not a
        // thing an operator turns off with the labels.
        let heard = chrome.mixed.contains_key(tile.key());
        if !chrome.labels && !heard {
            continue;
        }
        let lines = match chrome.labels {
            true => chrome.umd_lines,
            false => crate::labels::UmdLines {
                name: false,
                address: false,
            },
        };
        // The UMD: the same painter, the same style and the same words the
        // wire's are drawn with (MV-09) — sized from the tile, with a floor
        // so a window dragged small keeps text it can read.
        let umd = crate::labels::Umd::of(tile.label(), stream.map(|(stream, _)| stream.spec()))
            .heard(heard);
        crate::labels::paint_umd(
            &ctx.layer_painter(egui::LayerId::new(
                egui::Order::Background,
                egui::Id::new("tile-umds"),
            )),
            rect,
            &umd,
            crate::labels::UmdStyle::for_cell(rect.height(), UMD_FLOOR_POINTS),
            lines,
        );
    }
}

/// A tile's centred card: its first line strong, the rest small.
fn draw_tile_card(ctx: &egui::Context, index: usize, rect: egui::Rect, w: f32, lines: &[String]) {
    egui::Area::new(egui::Id::new(("tile-card", index)))
        .fixed_pos(rect.center())
        .pivot(egui::Align2::CENTER_CENTER)
        .constrain_to(rect)
        .show(ctx, |ui| {
            ui.set_max_width((w - 16.0).max(80.0));
            egui::Frame::window(ui.style()).show(ui, |ui| {
                let mut lines = lines.iter();
                if let Some(head) = lines.next() {
                    ui.label(egui::RichText::new(head).strong().size(15.0));
                }
                for line in lines {
                    ui.label(egui::RichText::new(line.as_str()).small());
                }
            });
        });
}

/// MV-12: what a difference tile's card says, or `None` when its picture
/// is up. The render pass's verdict; before its first, both are missing.
///
/// MV-32: its inputs are A and B, each named with what is routed to it,
/// so NO SIGNAL says which one to look at.
fn difference_lines(
    composition: &Composition,
    sources: &RunningSources,
    index: usize,
    shown: Option<&crate::difference::DifferenceDisplay>,
) -> Option<Vec<String>> {
    use crate::difference::DifferenceState;
    use crate::layout::Side;
    let layout = composition.layout();
    if !layout.tiles().get(index)?.is_difference() {
        return None;
    }
    // `A`, or `A (studio-mac · OBS)` when a stream is routed to it.
    let input = |side: Side| {
        let stream = layout
            .side_place(index, side)
            .and_then(|place| composition.stream_in_place(place))
            .and_then(|stream| sources.streams().get(stream));
        match stream {
            Some(stream) => (format!("{} ({})", side.letter(), stream.label()), true),
            None => (side.letter().to_string(), false),
        }
    };
    let ((a, a_routed), (b, b_routed)) = (input(Side::A), input(Side::B));
    let missing = |name: &str, routed: bool| match routed {
        true => format!("{name} has no signal."),
        false => format!("Nothing is routed to {name}."),
    };
    let state = shown.map_or(DifferenceState::Missing { a: true, b: true }, |shown| {
        shown.state
    });
    let mut lines = vec![crate::labels::NO_SIGNAL_TEXT.to_string()];
    match state {
        DifferenceState::Live(_) => return None,
        DifferenceState::Missing { a: true, b: true } if !a_routed && !b_routed => {
            lines.push("Nothing is routed to A or B.".to_string());
        }
        DifferenceState::Missing {
            a: missing_a,
            b: missing_b,
        } => {
            if missing_a {
                lines.push(missing(&a, a_routed));
            }
            if missing_b {
                lines.push(missing(&b, b_routed));
            }
        }
        DifferenceState::Unmatched => {
            lines.push(format!("{a} and {b} share no frame."));
            lines.push(format!(
                "None of the last {} frames of one is a frame of the other.",
                crate::difference::HELD
            ));
        }
        DifferenceState::Sizes {
            a: (aw, ah),
            b: (bw, bh),
        } => {
            lines.push(format!("{a} is {aw}x{ah}. {b} is {bw}x{bh}."));
            lines.push("Only pictures of one size can be subtracted.".to_string());
        }
    }
    Some(lines)
}

/// MV-12: a live difference tile's corner — the gain, and the PSNR when
/// there is one.
fn draw_difference_readout(
    ctx: &egui::Context,
    index: usize,
    rect: egui::Rect,
    w: f32,
    shown: &crate::difference::DifferenceDisplay,
    gain: u32,
) {
    let mut line = format!("×{gain}");
    match shown.psnr {
        Some(psnr) if psnr.is_infinite() => line.push_str("  PSNR Y ∞ (identical)"),
        Some(psnr) => line.push_str(&format!("  PSNR Y {psnr:.1} dB")),
        None => {}
    }
    // How the two frames were found to be one: said unless by timestamp,
    // the ordinary case.
    match shown.state {
        crate::difference::DifferenceState::Live(crate::difference::MatchedBy::Strip) => {
            line.push_str("  by frame strip")
        }
        crate::difference::DifferenceState::Live(crate::difference::MatchedBy::Picture) => {
            line.push_str("  by picture")
        }
        _ => {}
    }
    egui::Area::new(egui::Id::new(("tile-difference", index)))
        .fixed_pos(egui::pos2(rect.max.x - 4.0, rect.min.y + 4.0))
        .pivot(egui::Align2::RIGHT_TOP)
        .constrain_to(rect)
        .show(ctx, |ui| {
            ui.set_max_width((w - 8.0).max(40.0));
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(0xC0))
                .inner_margin(egui::Margin::symmetric(5, 3))
                .corner_radius(3.0)
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(line)
                            .monospace()
                            .size(12.0)
                            .color(egui::Color32::from_gray(0xE0)),
                    );
                });
        });
}

/// The rasters a set of re-sends is composed at.
fn rasters_of(walls: &[Box<dyn crate::resend::WallSink>]) -> Vec<(u32, u32)> {
    walls.iter().map(|wall| wall.raster()).collect()
}

/// The smallest big line a window's UMD is drawn at, in points: below
/// this a tile's name stops being something to read.
const UMD_FLOOR_POINTS: f32 = 11.0;

/// The wall's words at `raster` (MV-09): every tile's UMD, and NO SIGNAL
/// where a tile has no picture, laid out by the same painter the window's
/// UMDs are, in the wall's own pixels, for the render thread to paint and
/// burn into that raster's re-send.
#[allow(clippy::too_many_arguments)]
fn wall_words(
    ctx: &egui::Context,
    raster: (u32, u32),
    sources: &RunningSources,
    display: &[StreamDisplay],
    differences: &[crate::difference::DifferenceDisplay],
    composition: &Composition,
    umd_lines: crate::labels::UmdLines,
    mixed: &std::collections::BTreeMap<String, u64>,
) -> (Vec<egui::ClippedPrimitive>, egui::TexturesDelta) {
    use crate::viewstats::SignalState;
    let (width, height) = raster;
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(width as f32, height as f32),
        )),
        // A 4K wall's big line is ~60 px; the atlas must be able to hold it.
        max_texture_side: Some(8192),
        ..Default::default()
    };
    let layout = composition.layout();
    ctx.begin_pass(input);
    {
        let painter = ctx.layer_painter(egui::LayerId::background());
        for (index, tile) in layout.tiles().iter().enumerate() {
            let (x, y, w, h) = layout.cell(index, width, height);
            if w < 1.0 || h < 1.0 {
                continue;
            }
            let cell = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h));
            let stream = composition
                .stream_in_tile(index)
                .and_then(|s| Some((sources.streams().get(s)?, display.get(s)?)));
            let style = crate::labels::UmdStyle::for_cell(h, 0.0);
            // MV-23: the render pass's verdict, the one that decided
            // whether this tile's picture is composed into the output —
            // for a difference tile (MV-12), its own.
            let fed = match tile.is_difference() {
                true => differences.iter().any(|shown| {
                    shown.tile == index
                        && matches!(shown.state, crate::difference::DifferenceState::Live(_))
                }),
                false => stream.is_some_and(|(_, shown)| shown.signal == SignalState::Live),
            };
            if !fed {
                crate::labels::paint_no_signal(&painter, cell, style);
            }
            // MV-11: the speaker mark goes on the wire too — the output's
            // sound is this tile's (MV-31: among others), and a monitor
            // downstream should say so.
            let umd = crate::labels::Umd::of(tile.label(), stream.map(|(stream, _)| stream.spec()))
                .heard(!tile.is_difference() && mixed.contains_key(tile.key()));
            crate::labels::paint_umd(&painter, cell, &umd, style, umd_lines);
        }
    }
    let output = ctx.end_pass();
    let primitives = ctx.tessellate(output.shapes, output.pixels_per_point);
    (primitives, output.textures_delta)
}

/// The wall's two switches, as the tiles are drawn (MV-10).
struct TileChrome<'a> {
    /// A difference tile's gain, for its corner (MV-12).
    difference_gain: u32,
    /// Whether each tile's UMD strip is drawn.
    labels: bool,
    /// Which of its lines, when it is (MV-18).
    umd_lines: crate::labels::UmdLines,
    /// Each tile's recent counters, when the debug block is on.
    meters: Option<&'a crate::chrome::TileMeters>,
    /// MV-31: the tiles in the wall's mix, by key, with their mixed
    /// channels — whose UMDs carry the speaker mark, and whose meters mark
    /// those channels.
    mixed: &'a std::collections::BTreeMap<String, u64>,
    /// MV-11: where each tile's sound is found for its meter, when the
    /// debug block is on.
    sounds: Option<&'a crate::chrome::ChromeState>,
}

/// A number key's number, `0` to `9` (MV-11).
fn number_key(key: &str) -> Option<usize> {
    match key.as_bytes() {
        [digit @ b'0'..=b'9'] => Some(usize::from(digit - b'0')),
        _ => None,
    }
}

/// The key of the tile under `at`, in a window whose tiles fill `screen`
/// — as the tiles are drawn — or `None` over no tile, or over a difference
/// tile (MV-12), which has no sound of its own to choose.
fn tile_at(composition: &Composition, screen: egui::Rect, at: egui::Pos2) -> Option<String> {
    let layout = composition.layout();
    let (width, height) = (screen.width().max(1.0), screen.height().max(1.0));
    layout
        .tiles()
        .iter()
        .enumerate()
        .find(|(index, _)| {
            let (x, y, w, h) = layout.cell(*index, width as u32, height as u32);
            egui::Rect::from_min_size(
                egui::pos2(screen.min.x + x, screen.min.y + y),
                egui::vec2(w, h),
            )
            .contains(at)
        })
        .filter(|(_, tile)| !tile.is_difference())
        .map(|(_, tile)| tile.key().to_string())
}

/// Take one reading of every stream's counters for the debug block, and
/// forget streams that have left the wall.
fn record_meters(
    meters: &mut crate::chrome::TileMeters,
    sources: &RunningSources,
    shown: &[StreamDisplay],
    now: Instant,
) {
    let mut keys = Vec::with_capacity(sources.len());
    for (stream, display) in sources.streams().iter().zip(shown) {
        let key = stream.description();
        meters.record(
            key,
            crate::chrome::sample(stream, &display.session, display.stats.upload(), now),
        );
        keys.push(key);
    }
    meters.keep_only(&keys);
}

/// What a viewer window says about itself on its NO SIGNAL card, beyond
/// what its streams say (V-05).
struct Placard<'a> {
    /// The window's name, when it has one of its own.
    name: Option<&'a str>,
    /// [`Patcher::set_notes`]'s lines.
    notes: &'a [String],
    /// Whether to say that `n` renames it.
    renamable: bool,
}

/// A centered card for every stream with no signal, over its black
/// picture (MV-23). Independent of the stats overlay's visibility.
///
/// **A window with no streams at all still gets a card** (V-05): a viewer
/// window is a destination the operator opened, and before anything is
/// routed to it — or after it was unrouted — it says its name and NO
/// SIGNAL rather than being a black rectangle.
fn draw_no_signal(
    ctx: &egui::Context,
    sources: &RunningSources,
    display: &[StreamDisplay],
    placard: &Placard,
    identity: Option<&str>,
    iface: Option<&str>,
    now: Instant,
) {
    use crate::viewstats::SignalState;
    if sources.is_empty() {
        let lines = empty_card_lines(placard.name, placard.notes, placard.renamable);
        draw_card(ctx, &[lines], identity);
        return;
    }
    let mut cards: Vec<Vec<String>> = Vec::new();
    for (stream, shown) in sources.streams().iter().zip(display) {
        // MV-23: the verdict the picture was drawn by.
        let state = shown.signal;
        // N-31: said over a live picture too — it is glitching, and this
        // is why.
        if let Some(pair) = shown.session.two_senders {
            cards.push(two_senders_lines(
                stream.label(),
                pair,
                stream.description(),
            ));
            continue;
        }
        if state == SignalState::Live {
            continue;
        }
        if let Some(arriving) = shown.session.raster_mismatch {
            cards.push(raster_mismatch_lines(
                stream.label(),
                arriving,
                stream.description(),
                iface,
            ));
            continue;
        }
        cards.push(no_signal_lines(
            stream.label(),
            stream.description(),
            iface,
            state,
            now.saturating_duration_since(shown.stats.started()),
            shown
                .stats
                .last_frame_at()
                .map(|at| now.saturating_duration_since(at)),
            shown.session.packets_placed,
            // V-03: read straight off the session's own atomics rather
            // than through the render thread, because it is state about
            // the wire and not a number this display measured.
            stream.link().and_then(|link| link.note()),
        ));
    }
    if cards.is_empty() {
        return;
    }
    // The window's own notes go under the stream's card: a route that
    // cannot be shown, or an engine that is not running, is worth saying
    // while the picture is dark and not worth covering it while it is not.
    if let Some(last) = cards.last_mut() {
        last.extend(placard.notes.iter().cloned());
    }
    draw_card(ctx, &cards, identity);
}

/// The card itself: each entry's first line as a heading, the rest under
/// it, and the identity line at the foot.
fn draw_card(ctx: &egui::Context, cards: &[Vec<String>], identity: Option<&str>) {
    egui::Area::new(egui::Id::new("no-signal"))
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            egui::Frame::window(ui.style()).show(ui, |ui| {
                for (i, lines) in cards.iter().enumerate() {
                    if i > 0 {
                        ui.separator();
                    }
                    let mut lines = lines.iter();
                    if let Some(head) = lines.next() {
                        ui.label(egui::RichText::new(head).strong().size(18.0));
                    }
                    for line in lines {
                        ui.label(line.as_str());
                    }
                }
                if let Some(identity) = identity {
                    ui.separator();
                    ui.label(egui::RichText::new(identity).small().weak());
                }
            });
        });
}

/// A window's notes ([`Patcher::set_notes`]) on a window drawn tile by
/// tile: short, small, top centre, where the MENU button and a tile's
/// debug block are not.
/// The wall's GPU budget (MV-19): top right, in the debug block's style.
fn draw_gpu_budget(ctx: &egui::Context, lines: &[String]) {
    egui::Area::new(egui::Id::new("gpu-budget"))
        .anchor(egui::Align2::RIGHT_TOP, [-4.0, 4.0])
        .order(egui::Order::Foreground)
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(0xC0))
                .inner_margin(egui::Margin::symmetric(5, 3))
                .corner_radius(3.0)
                .show(ui, |ui| {
                    for line in lines {
                        ui.label(
                            egui::RichText::new(line.as_str())
                                .monospace()
                                .size(11.0)
                                .color(egui::Color32::from_gray(0xE0)),
                        );
                    }
                });
        });
}

fn draw_notes(ctx: &egui::Context, notes: &[String]) {
    egui::Area::new(egui::Id::new("window-notes"))
        .anchor(egui::Align2::CENTER_TOP, [0.0, 8.0])
        .order(egui::Order::Foreground)
        .interactable(false)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(0xC0))
                .inner_margin(egui::Margin::symmetric(8, 4))
                .corner_radius(3.0)
                .show(ui, |ui| {
                    for line in notes {
                        ui.label(
                            egui::RichText::new(line.as_str())
                                .size(12.0)
                                .color(egui::Color32::from_gray(0xE8)),
                        );
                    }
                });
        });
}

/// The lines of an empty viewer window's card — pure, like
/// [`no_signal_lines`], so the words are testable without a window (V-05).
///
/// Short lines, one fact each: the name first, because a desk with three
/// dark windows on it is told apart by name, and then only what the
/// operator can act on.
fn empty_card_lines(name: Option<&str>, notes: &[String], renamable: bool) -> Vec<String> {
    let mut lines = vec![
        name.unwrap_or("LunaLux Viewer").to_string(),
        "NO SIGNAL".to_string(),
        "Nothing is routed here.".to_string(),
    ];
    lines.extend(notes.iter().cloned());
    if renamable {
        lines.push("Press N to rename.".to_string());
    }
    lines
}

/// The name field, while it is open (V-05, V-06).
#[derive(Default)]
struct Naming {
    /// What has been typed so far.
    typed: String,
    /// The tool's *New Window…* line this names a window for; `None` is a
    /// rename of this window.
    new_window: Option<String>,
}

/// Where the name field has got to after one pass.
enum NameField {
    Editing,
    Done,
    Cancelled,
}

/// The name field `n` opens (V-05): one line of text over the picture,
/// Enter to keep it and Escape to leave the name as it was.
fn draw_name_field(ctx: &egui::Context, heading: &str, typed: &mut String) -> NameField {
    let mut outcome = NameField::Editing;
    egui::Area::new(egui::Id::new("name-field"))
        .anchor(egui::Align2::CENTER_TOP, [0.0, 24.0])
        .show(ctx, |ui| {
            egui::Frame::window(ui.style()).show(ui, |ui| {
                ui.label(egui::RichText::new(heading).strong());
                let field = ui.add(egui::TextEdit::singleline(typed).desired_width(260.0));
                let (enter, escape) = ui.input(|input| {
                    (
                        input.key_pressed(egui::Key::Enter),
                        input.key_pressed(egui::Key::Escape),
                    )
                });
                if escape {
                    outcome = NameField::Cancelled;
                } else if enter && field.lost_focus() {
                    outcome = NameField::Done;
                } else if !field.has_focus() {
                    field.request_focus();
                }
                ui.label(
                    egui::RichText::new("Enter to save · Esc to cancel")
                        .small()
                        .weak(),
                );
            });
        });
    outcome
}

/// The no-signal card's lines for one stream — pure, so the wording is
/// testable without a GPU (V-01).
///
/// `link_note` is what the receive path has to say about the interface,
/// and it is the difference between a recovery nobody was told about and
/// one that was stated (V-03): "waiting" and "the interface came back and
/// I have rejoined" are different situations to an operator watching a
/// dark picture, and the second one means the picture is about to return.
/// It goes above the "listening on" line because it explains it, and it
/// leaves with the whole card the moment frames arrive.
#[allow(clippy::too_many_arguments)]
fn no_signal_lines(
    label: &str,
    description: &str,
    iface: Option<&str>,
    state: crate::viewstats::SignalState,
    waited: std::time::Duration,
    last_seen: Option<std::time::Duration>,
    packets: u64,
    link_note: Option<String>,
) -> Vec<String> {
    use crate::viewstats::SignalState;
    // MV-23: "no signal yet" and "signal lost" look the same — a black
    // picture that says NO SIGNAL — and differ only beneath it.
    // The head is the wire's words (MV-09), so a tile says the same thing in
    // the window as on the output.
    let mut lines = vec![crate::labels::NO_SIGNAL_TEXT.to_string()];
    match state {
        SignalState::NeverSeen => {
            lines.push(format!("{label} — nothing has arrived yet"));
            lines.push(format!("waiting {}s", waited.as_secs()));
        }
        SignalState::Lost => match last_seen {
            Some(ago) => lines.push(format!(
                "{label} — signal lost {:.1}s ago",
                ago.as_secs_f32()
            )),
            None => lines.push(format!("{label} — signal lost")),
        },
        SignalState::Live => return Vec::new(),
    }
    if let Some(note) = link_note {
        lines.push(note);
    }
    match iface {
        Some(iface) => lines.push(format!("listening on {description} via {iface}")),
        None => lines.push(format!("listening on {description}")),
    }
    // Live counter: "0" and "counting but not decodable" are different
    // problems, and this line is what tells them apart at a glance.
    lines.push(format!("packets received {packets}"));
    lines
}

/// The no-signal card's lines for a stream whose picture is smaller than
/// its description (MV-16) — pure, like [`no_signal_lines`].
///
/// Its frames are arriving, so "waiting" and "last seen" would be wrong;
/// what the operator needs is what is arriving and what to do about it.
fn raster_mismatch_lines(
    label: &str,
    (width, height): (u32, u32),
    description: &str,
    iface: Option<&str>,
) -> Vec<String> {
    let mut lines = vec![
        crate::labels::NO_SIGNAL_TEXT.to_string(),
        format!("{label} is sending {width}x{height}."),
        "That is smaller than its description.".to_string(),
        "Re-route it.".to_string(),
    ];
    match iface {
        Some(iface) => lines.push(format!("listening on {description} via {iface}")),
        None => lines.push(format!("listening on {description}")),
    }
    lines
}

/// What a tile or a window says when two senders are heard on its stream's
/// group (N-31): the two addresses, and what to do. Over the picture, which
/// is two streams' packets interleaved — glitching, and now saying why.
fn two_senders_lines(
    label: &str,
    (first, other): (std::net::Ipv4Addr, std::net::Ipv4Addr),
    description: &str,
) -> Vec<String> {
    vec![
        "TWO SENDERS".to_string(),
        format!("{label}: two senders on {description}."),
        format!("{first} and {other} both send there."),
        "Stop one, or give it a group of its own.".to_string(),
    ]
}

/// One stream's lines of the overlay.
fn stream_block(
    ui: &mut egui::Ui,
    source: &RunningSource,
    shown: &StreamDisplay,
    now: Instant,
    detail: bool,
) {
    let stats = &shown.stats;
    let session = &shown.session;
    let pacing = shown.pacing;
    ui.label(egui::RichText::new(source.description()).strong());

    let geometry = stats
        .geometry()
        .map(|(w, h)| format!("{w}x{h}"))
        .unwrap_or_else(|| "waiting for the first frame".into());
    if detail {
        ui.separator();
        ui.label(format!("geometry   {geometry}"));
        ui.label(format!(
            "stream     {} fps on the sender's clock (RTP timestamps)",
            rate(stats.stream_fps())
        ));
        ui.label(format!("display    {} fps", rate(stats.display_fps())));
        ui.label(format!(
            "shown      {} frames, {} skipped by this viewer (largest gap {})",
            stats.frames_shown(),
            stats.index_gaps(),
            stats.largest_gap()
        ));

        // ADR 0010 decision 1, on screen: what the sender's clock is
        // doing relative to ours, and what this display did about it.
        // Never assumed — the estimator says how much measurement is
        // behind the numbers, and dashes mean "not yet", not "zero".
        ui.separator();
        // The same rate as the "stream" line above, measured against
        // *our* clock instead of the sender's. The difference between
        // the two lines is the drift, which is the whole point.
        ui.label(format!(
            "sender     {} fps on ours — {} ({})",
            rate(session.rate.source_fps()),
            ppm(session.rate.drift_ppm(), "drift"),
            session.rate.state
        ));
        ui.label(format!(
            "media      {} vs the SDP's {}",
            ppm(session.rate.media_ppm(), "offset"),
            declared_rate(source),
        ));
        ui.label(format!(
            "pacing     {} repeated / {} skipped{}",
            pacing.frames_repeated,
            pacing.frames_skipped_pacing,
            if pacing.schedule_resyncs > 0 {
                format!(" / {} resyncs", pacing.schedule_resyncs)
            } else {
                String::new()
            }
        ));
        ui.label(format!(
            "latency    p50 {} / p99 {} arrival to delivery",
            millis(session.latency.p50_ns),
            millis(session.latency.p99_ns),
        ));
        ui.label(format!("upload     {}", upload_line(stats.upload())));
        ui.separator();
    } else {
        ui.label(format!(
            "{geometry}  ·  {} fps stream / {} fps display  ·  upload {}",
            rate(stats.stream_fps()),
            rate(stats.display_fps()),
            upload_line(stats.upload()),
        ));
    }

    // A damaged frame's holes hold the *previous* frame's pixels, so it
    // can look perfectly plausible. This indicator is the only thing that
    // says otherwise.
    match stats.damage_flash(now) {
        Some(missing) => {
            let text = if missing == 0 {
                "DAMAGED — marker packet lost, wholeness unproven".to_string()
            } else {
                format!("DAMAGED — {missing} packets missing")
            };
            ui.label(egui::RichText::new(text).color(egui::Color32::from_rgb(255, 80, 80)));
        }
        None => {
            ui.label(format!(
                "integrity  {} damaged so far",
                stats.damaged_frames()
            ));
        }
    }

    if detail {
        ui.separator();
    }
    ui.label(format!(
        "session    {} ok / {} damaged / {} dropped",
        session.frames_completed,
        session.frames_damaged,
        session.frames_dropped()
    ));
    ui.label(format!(
        "packets    {} placed / {} lost ({} events)",
        session.packets_placed, session.packets_lost, session.loss_events
    ));
    ui.label(format!(
        "rx         {} packets, {} drops, {} kernel-tap, {} resyncs",
        session.rx.packets,
        session.rx.drops(),
        session.rx.drops_bpf_kernel,
        session.sequence_resyncs
    ));
    // What the tap was granted (R-44): kernel-tap drops above mean
    // little without the buffer they overflowed.
    if detail {
        if let Some(note) = source.receiver().and_then(|r| r.receive_path_note()) {
            ui.label(format!("path       {note}"));
        }
    }
}

fn rate(value: Option<f64>) -> String {
    match value {
        Some(fps) => format!("{fps:6.2}"),
        None => "  --  ".to_string(),
    }
}

/// A ppm figure with its sign, or a dash while it is unknown. A dash is
/// deliberately not a zero: "we have not measured it yet" and "the clocks
/// agree" are different claims, and only one of them is safe to make.
fn ppm(value: Option<f64>, label: &str) -> String {
    match value {
        Some(ppm) => format!("{ppm:+.1} ppm {label}"),
        None => format!("-- ppm {label}"),
    }
}

fn millis(ns: Option<u64>) -> String {
    match ns {
        Some(ns) => format!("{:5.1} ms", ns as f64 / 1e6),
        None => "  --  ".to_string(),
    }
}

/// What this stream's frames are costing to put on the GPU, as the overlay
/// says it: mean and worst, both in milliseconds, against the ~16.7 ms a
/// 60 fps refresh has to spend.
pub fn upload_line(cost: UploadCost) -> String {
    match (cost.mean_upload_ns(), cost.mean_dispatch_ns()) {
        (Some(upload), Some(dispatch)) => format!(
            "{:.2} ms copy + {:.2} ms submit (worst {:.2} / {:.2})",
            upload / 1e6,
            dispatch / 1e6,
            cost.upload_max_ns as f64 / 1e6,
            cost.dispatch_max_ns as f64 / 1e6,
        ),
        _ => "-- (no frame has gone up yet)".to_string(),
    }
}

/// What the stream's description claimed its rate was, for the line that
/// reports how far the sender is from it.
fn declared_rate(source: &RunningSource) -> String {
    let rate = source.frame_rate();
    if rate.num == 0 {
        "(undeclared)".to_string()
    } else {
        format!("{rate} fps")
    }
}

/// How many columns and rows `count` pictures are laid out in.
///
/// Squarish rather than a single row, because the rasters are wide: three
/// 16:9 pictures across a 16:9 window are 320x180 each, and the same three
/// in a 2x2 grid are 480x270. The fourth cell of a three-stream grid stays
/// empty, which is the honest thing for it to be.
pub(crate) fn grid(count: usize) -> (u32, u32) {
    let count = count.max(1) as u32;
    let columns = (count as f64).sqrt().ceil() as u32;
    let rows = count.div_ceil(columns);
    (columns.max(1), rows.max(1))
}

/// The window size a `columns` x `rows` grid opens at: one
/// [`INITIAL_CELL`] per cell, scaled down to fit [`MAX_INITIAL_WINDOW`]
/// when that would be bigger than a laptop screen.
pub(crate) fn initial_window_size(columns: u32, rows: u32) -> (u32, u32) {
    let (width, height) = (INITIAL_CELL.0 * columns, INITIAL_CELL.1 * rows);
    let scale = (MAX_INITIAL_WINDOW.0 as f64 / width as f64)
        .min(MAX_INITIAL_WINDOW.1 as f64 / height as f64)
        .min(1.0);
    (
        ((width as f64 * scale) as u32).max(1),
        ((height as f64 * scale) as u32).max(1),
    )
}

/// The rectangle of the window that the `index`th picture of a
/// `columns` x `rows` grid gets, in physical pixels.
///
/// Integer arithmetic that divides the window exactly: each cell's edges
/// are computed from the window's own dimensions rather than from a cell
/// width multiplied out, so rounding never leaves a seam of unpainted
/// pixels or overruns the last column.
pub(crate) fn cell(
    index: usize,
    columns: u32,
    rows: u32,
    width: u32,
    height: u32,
) -> (f32, f32, f32, f32) {
    let (columns, rows) = (columns.max(1), rows.max(1));
    let column = index as u32 % columns;
    let row = (index as u32 / columns).min(rows - 1);
    let left = width * column / columns;
    let right = width * (column + 1) / columns;
    let top = height * row / rows;
    let bottom = height * (row + 1) / rows;
    (
        left as f32,
        top as f32,
        right.saturating_sub(left) as f32,
        bottom.saturating_sub(top) as f32,
    )
}

/// The viewport rectangle that shows a `frame_w` x `frame_h` picture inside
/// the `cell` rectangle without distorting it.
///
/// Pixel aspect ratio is assumed square, which is true of every raster this
/// project targets; anamorphic formats would need the SDP to say so.
pub(crate) fn letterbox(
    frame_w: u32,
    frame_h: u32,
    cell: (f32, f32, f32, f32),
) -> (f32, f32, f32, f32) {
    let (fw, fh) = (frame_w.max(1) as f32, frame_h.max(1) as f32);
    let (cx, cy, cw, ch) = cell;
    let (cw, ch) = (cw.max(0.0), ch.max(0.0));
    let scale = (cw / fw).min(ch / fh);
    let (w, h) = (fw * scale, fh * scale);
    (
        cx + ((cw - w) / 2.0).max(0.0),
        cy + ((ch - h) / 2.0).max(0.0),
        w,
        h,
    )
}

/// Prefer a non-sRGB surface format.
///
/// The unpacked texels are already display-encoded 8-bit values — the same
/// bytes `lunalux-probe` writes into a PNG. An `*Srgb` surface would have
/// the hardware apply a transfer function to them on write, which is a
/// second and wrong colour conversion. egui wants a gamma-space target for
/// the same reason.
fn choose_surface_format(capabilities: &wgpu::SurfaceCapabilities) -> wgpu::TextureFormat {
    capabilities
        .formats
        .iter()
        .copied()
        .find(|f| !f.is_srgb())
        .unwrap_or_else(|| {
            lunalux_log::say!(
                "viewer-dev: this surface offers only sRGB formats; the picture will be \
                 lighter than the stream's actual values."
            );
            capabilities.formats[0]
        })
}

#[cfg(test)]
mod tests {
    use super::{cell, grid, initial_window_size, letterbox, MAX_INITIAL_WINDOW};

    /// MV-11: `0` to `9` are numbers, and nothing else is.
    #[test]
    fn a_number_key_is_one_digit() {
        use super::number_key;
        assert_eq!(number_key("0"), Some(0));
        assert_eq!(number_key("7"), Some(7));
        assert_eq!(number_key("10"), None);
        assert_eq!(number_key("a"), None);
        assert_eq!(number_key(""), None);
    }

    /// MV-11: a click chooses the tile under it, as the tiles are drawn —
    /// and nothing over a difference tile, which has no sound to choose.
    #[test]
    fn a_click_finds_the_tile_under_it() {
        use super::tile_at;
        use crate::layout::{Composition, Layout};
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let quad = Composition::in_order(Layout::preset("2x2").expect("a preset"), 0);
        assert_eq!(
            tile_at(&quad, screen, egui::pos2(100.0, 100.0)).as_deref(),
            Some("1")
        );
        assert_eq!(
            tile_at(&quad, screen, egui::pos2(700.0, 100.0)).as_deref(),
            Some("2")
        );
        assert_eq!(
            tile_at(&quad, screen, egui::pos2(700.0, 500.0)).as_deref(),
            Some("4")
        );
        assert_eq!(
            tile_at(&quad, screen, egui::pos2(900.0, 100.0)),
            None,
            "off the wall"
        );

        let pair = Composition::in_order(
            Layout::parse("tile 0 0 0.5 1 raw\ndiff 0.5 0 0.5 1 diff\n").expect("a layout"),
            0,
        );
        let found: Vec<Option<String>> = [(10.0, 10.0), (790.0, 10.0)]
            .into_iter()
            .map(|(x, y)| tile_at(&pair, screen, egui::pos2(x, y)))
            .collect();
        assert_eq!(found, [Some("raw".to_string()), None]);
    }

    /// The whole window, as a single-stream grid gives it.
    fn whole(width: u32, height: u32) -> (f32, f32, f32, f32) {
        cell(0, 1, 1, width, height)
    }

    #[test]
    fn a_matching_aspect_ratio_fills_the_window() {
        let (x, y, w, h) = letterbox(1920, 1080, whole(960, 540));
        assert_eq!((x, y, w, h), (0.0, 0.0, 960.0, 540.0));
    }

    #[test]
    fn a_wider_picture_gets_bars_above_and_below() {
        // 16:9 into a square window.
        let (x, y, w, h) = letterbox(1920, 1080, whole(800, 800));
        assert_eq!((x, w), (0.0, 800.0));
        assert_eq!(h, 450.0);
        assert_eq!(y, 175.0);
    }

    #[test]
    fn a_taller_picture_gets_bars_left_and_right() {
        let (x, y, w, h) = letterbox(1080, 1920, whole(800, 800));
        assert_eq!((y, h), (0.0, 800.0));
        assert_eq!(w, 450.0);
        assert_eq!(x, 175.0);
    }

    #[test]
    fn the_odd_geometry_case_keeps_its_shape() {
        // 64x36 is 16:9 in miniature; blown up into a 4:3 window it must
        // still be 16:9, not stretched.
        let (_, _, w, h) = letterbox(64, 36, whole(800, 600));
        assert!((w / h - 64.0 / 36.0).abs() < 1e-6, "{w}x{h}");
        // And a genuinely non-16:9 raster keeps its own ratio.
        let (_, _, w, h) = letterbox(64, 64, whole(800, 600));
        assert!((w - h).abs() < 1e-6, "{w}x{h}");
    }

    #[test]
    fn a_degenerate_window_does_not_produce_a_nan_viewport() {
        let (x, y, w, h) = letterbox(1920, 1080, whole(0, 0));
        for value in [x, y, w, h] {
            assert!(value.is_finite(), "{value}");
        }
    }

    #[test]
    fn one_stream_is_one_cell_and_three_fit_in_a_two_by_two() {
        assert_eq!(grid(0), (1, 1));
        assert_eq!(grid(1), (1, 1));
        assert_eq!(grid(2), (2, 1));
        assert_eq!(grid(3), (2, 2));
        assert_eq!(grid(4), (2, 2));
        assert_eq!(grid(5), (3, 2));
        assert_eq!(grid(9), (3, 3));
    }

    #[test]
    fn the_cells_of_a_grid_tile_the_window_exactly() {
        // No seam of unpainted pixels between cells, and nothing hanging
        // over the right or bottom edge — including at a window width the
        // column count does not divide.
        let (columns, rows) = grid(3);
        let (width, height) = (1001u32, 667u32);
        let mut covered = 0.0f32;
        for index in 0..4 {
            let (x, y, w, h) = cell(index, columns, rows, width, height);
            assert!(x + w <= width as f32, "cell {index} overruns the width");
            assert!(y + h <= height as f32, "cell {index} overruns the height");
            covered += w * h;
        }
        assert_eq!(covered, (width * height) as f32);
    }

    #[test]
    fn cells_of_a_three_stream_grid_are_distinct_quadrants() {
        let (columns, rows) = grid(3);
        let cells: Vec<_> = (0..3)
            .map(|index| cell(index, columns, rows, 960, 540))
            .collect();
        assert_eq!(cells[0], (0.0, 0.0, 480.0, 270.0));
        assert_eq!(cells[1], (480.0, 0.0, 480.0, 270.0));
        assert_eq!(cells[2], (0.0, 270.0, 480.0, 270.0));
    }

    #[test]
    fn a_picture_is_letterboxed_inside_its_own_cell_not_the_window() {
        let (columns, rows) = grid(3);
        // The bottom-left cell of a 2x2 grid over a 16:9 window is itself
        // 16:9, so a 16:9 picture fills it and sits at its origin — not at
        // the window's.
        let cell = cell(2, columns, rows, 960, 540);
        let (x, y, w, h) = letterbox(1920, 1080, cell);
        assert_eq!((x, y, w, h), (0.0, 270.0, 480.0, 270.0));
    }

    #[test]
    fn an_index_past_the_last_cell_stays_inside_the_window() {
        // `grid` never produces fewer cells than streams, but the
        // arithmetic must not walk off the window if it ever did.
        let (x, y, w, h) = cell(9, 2, 2, 960, 540);
        assert!(x + w <= 960.0 && y + h <= 540.0, "{x},{y} {w}x{h}");
    }

    #[test]
    fn a_grid_never_opens_a_window_bigger_than_the_cap() {
        for count in 1..=9usize {
            let (columns, rows) = grid(count);
            let (width, height) = initial_window_size(columns, rows);
            assert!(
                width <= MAX_INITIAL_WINDOW.0 && height <= MAX_INITIAL_WINDOW.1,
                "{count} streams opened {width}x{height}"
            );
        }
        // One stream still opens at exactly the size it always has.
        assert_eq!(initial_window_size(1, 1), (960, 540));
    }
}

/// MV-13: a tile whose routed stream's raster changes — a new SDP on
/// re-route, or any other event that hands the tile frames of a different
/// geometry — must end up exactly as if it had just been freshly routed:
/// aspect-correct, centred, letterboxed. `advance_picture`
/// ([`crate::render`]) reallocates [`crate::unpack::Unpacker`] whenever a
/// frame's dimensions differ from what it is currently holding; what this
/// checks is that doing so **really is** indistinguishable from a fresh
/// route, rather than merely updating the numbers `letterbox` reads.
#[cfg(test)]
mod raster_change_tests {
    use super::letterbox;
    use crate::gpu::{GpuContext, GpuError};
    use crate::unpack::Unpacker;

    fn gpu(what: &str) -> Option<GpuContext> {
        match GpuContext::headless() {
            Ok(context) => {
                eprintln!("{what}: running on {}", context.describe());
                Some(context)
            }
            Err(GpuError::NoAdapter { backends }) => {
                eprintln!(
                    "SKIPPING {what}: no wgpu adapter on this machine (enabled backends: \
                     {backends}). The raster-change path was NOT validated in this run."
                );
                None
            }
            Err(e) => panic!("the GPU refused to start up: {e}"),
        }
    }

    fn frame_of(width: u32, height: u32) -> Vec<u8> {
        vec![0u8; st2110_core::scanline::frame_bytes(width, height).expect("a valid test geometry")]
    }

    #[test]
    fn a_tile_follows_1080p_to_720p_and_back_like_a_fresh_route_each_time() {
        let Some(gpu) = gpu("a_tile_follows_1080p_to_720p_and_back_like_a_fresh_route_each_time")
        else {
            return;
        };
        // A cell that is not 16:9, so a stale (frozen) geometry would show
        // up as the wrong letterbox bars, not merely as the wrong scale —
        // 1080p and 720p share an aspect ratio, so the bars alone would
        // otherwise hide a tile that never actually resized.
        let cell = (0.0, 0.0, 700.0, 500.0);

        // One tile, routed once, and then patched through the brief's own
        // repro: 1080p, stopped and become 720p, started again at 1080p.
        let mut tile = Unpacker::new(&gpu.device, 1920, 1080).expect("the tile's first route");

        for (width, height) in [(1920u32, 1080u32), (1280, 720), (1920, 1080)] {
            tile.resize(&gpu.device, width, height)
                .unwrap_or_else(|e| panic!("resizing the tile to {width}x{height}: {e}"));
            let fresh =
                Unpacker::new(&gpu.device, width, height).expect("a fresh route to this geometry");

            assert_eq!(
                (tile.width(), tile.height(), tile.frame_bytes()),
                (fresh.width(), fresh.height(), fresh.frame_bytes()),
                "{width}x{height}: a tile that changed raster mid-route reports different \
                 geometry than a fresh route to the same raster would"
            );
            assert_eq!(
                letterbox(tile.width(), tile.height(), cell),
                letterbox(fresh.width(), fresh.height(), cell),
                "{width}x{height}: a tile that changed raster mid-route letterboxes \
                 differently than a fresh route would"
            );

            // Not just the numbers `letterbox` reads: the tile must really
            // have reallocated for the new geometry, so it takes exactly
            // that geometry's frame and nothing sized for the one before.
            let frame = frame_of(width, height);
            assert!(
                tile.upload(&gpu.queue, &frame).is_ok(),
                "{width}x{height}: a tile that changed raster mid-route would not accept a \
                 frame of its own, current geometry"
            );
        }
    }
}

#[cfg(test)]
mod no_signal_tests {
    /// MV-16: the card says what is arriving and what to do, in short
    /// lines, and nothing about waiting — frames are arriving.
    #[test]
    fn a_smaller_picture_says_so_and_what_to_do() {
        let lines =
            super::raster_mismatch_lines("CAM 2", (1280, 720), "239.1.1.2:5004", Some("en8"));
        assert_eq!(
            lines,
            [
                "NO SIGNAL",
                "CAM 2 is sending 1280x720.",
                "That is smaller than its description.",
                "Re-route it.",
                "listening on 239.1.1.2:5004 via en8",
            ]
        );
    }

    use super::*;
    use crate::viewstats::SignalState;
    use std::time::Duration;

    #[test]
    fn the_card_says_what_it_joined_how_long_and_how_many_packets() {
        let lines = no_signal_lines(
            "SDI 1",
            "live 239.10.10.1:5004",
            Some("bridge0"),
            SignalState::NeverSeen,
            Duration::from_secs(12),
            None,
            0,
            None,
        );
        let text = lines.join("\n");
        assert_eq!(lines[0], "NO SIGNAL", "{text}");
        assert!(text.contains("SDI 1 — nothing has arrived yet"), "{text}");
        assert!(text.contains("waiting 12s"), "{text}");
        assert!(
            text.contains("listening on live 239.10.10.1:5004 via bridge0"),
            "{text}"
        );
        assert!(text.contains("packets received 0"), "{text}");
    }

    #[test]
    fn lost_is_told_apart_from_never_seen() {
        let lines = no_signal_lines(
            "SDI 1",
            "live 239.10.10.1:5004",
            None,
            SignalState::Lost,
            Duration::from_secs(60),
            Some(Duration::from_millis(4200)),
            15_727_868,
            None,
        );
        let text = lines.join("\n");
        assert!(text.contains("SDI 1 — signal lost 4.2s ago"), "{text}");
        assert!(
            text.contains("packets received 15727868"),
            "a live counter distinguishes 'nothing arriving' from 'arriving but undecodable': {text}"
        );
    }

    /// MV-23: "no signal yet" and "signal lost" look the same — the
    /// picture is black and the card's head is NO SIGNAL — and differ only
    /// in the words beneath. The raster mismatch too (MV-16).
    #[test]
    fn every_reason_for_no_picture_is_headed_no_signal() {
        let never = no_signal_lines(
            "SDI 1",
            "live",
            None,
            SignalState::NeverSeen,
            Duration::from_secs(3),
            None,
            0,
            None,
        );
        let lost = no_signal_lines(
            "SDI 1",
            "live",
            None,
            SignalState::Lost,
            Duration::from_secs(3),
            Some(Duration::from_millis(120)),
            10,
            None,
        );
        let mismatch = raster_mismatch_lines("SDI 1", (1280, 720), "live", None);
        for lines in [&never, &lost, &mismatch] {
            assert_eq!(lines[0], crate::labels::NO_SIGNAL_TEXT, "{lines:?}");
        }
        assert_ne!(never[1], lost[1], "the words beneath still differ");
        assert_eq!(lost[1], "SDI 1 — signal lost 0.1s ago");
    }

    /// V-05: a viewer window with nothing routed to it introduces itself
    /// by name and says NO SIGNAL, rather than being a black rectangle.
    #[test]
    fn an_empty_viewer_window_says_its_name_and_no_signal() {
        let notes = vec!["Route to it as Studio.viewer.Viewer 1".to_string()];
        let lines = empty_card_lines(Some("Viewer 1"), &notes, true);
        assert_eq!(
            lines,
            [
                "Viewer 1",
                "NO SIGNAL",
                "Nothing is routed here.",
                "Route to it as Studio.viewer.Viewer 1",
                "Press N to rename.",
            ]
        );
        // A window whose name is not the operator's to change does not
        // offer to change it.
        assert!(!empty_card_lines(None, &[], false)
            .iter()
            .any(|line| line.contains("rename")));
    }

    #[test]
    fn a_live_stream_gets_no_card_at_all() {
        let lines = no_signal_lines(
            "SDI 1",
            "live",
            None,
            SignalState::Live,
            Duration::ZERO,
            None,
            1,
            None,
        );
        assert!(lines.is_empty());
    }

    /// V-03: a recovery the operator can read. The card already says the
    /// picture is gone; this is the line that says the cable event is over
    /// and the receiver has done its part, so nobody re-patches a route
    /// that was never wrong.
    #[test]
    fn the_card_says_when_the_interface_came_back_and_was_rejoined() {
        let lines = no_signal_lines(
            "SDI 1",
            "live 239.10.10.1:5004",
            Some("en5"),
            SignalState::Lost,
            Duration::from_secs(90),
            Some(Duration::from_millis(8100)),
            15_727_868,
            Some("en5 came back as 10.0.0.100 — this receiver has re-attached to it".to_string()),
        );
        let text = lines.join("\n");
        assert!(text.contains("signal lost"), "{text}");
        assert!(text.contains("en5 came back as 10.0.0.100"), "{text}");
        assert!(
            text.find("came back").unwrap() < text.find("listening on").unwrap(),
            "the explanation belongs above the thing it explains: {text}"
        );
    }

    /// And while it is still away, the card says that rather than leaving
    /// "signal lost" to be read as a routing mistake.
    #[test]
    fn the_card_says_when_the_interface_is_the_thing_that_is_missing() {
        let lines = no_signal_lines(
            "SDI 1",
            "live 239.10.10.1:5004",
            Some("en5"),
            SignalState::Lost,
            Duration::from_secs(90),
            Some(Duration::from_millis(2000)),
            15_727_868,
            Some("en5 is not on this machine right now — waiting for it to come back".to_string()),
        );
        let text = lines.join("\n");
        assert!(text.contains("not on this machine"), "{text}");
    }
}
