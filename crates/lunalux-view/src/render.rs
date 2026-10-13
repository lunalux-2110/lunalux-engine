//! The render thread: everything that touches the GPU, off the thread that
//! answers the mouse.
//!
//! P-02 is the reason this module exists. The viewer used to redraw inline
//! on the event-loop thread, which meant the thread macOS delivers
//! mouse-down on spent most of its life inside `get_current_texture` —
//! blocked on vsync — or copying five megabytes a stream into a staging
//! buffer. A window drag cannot begin until AppKit has the mouse-down, so
//! the drag waited for whatever the redraw was doing: measured at p50
//! 8.4 ms, p99 43.8 ms and a worst case of 270 ms with three 1080p60
//! streams. Real Mac apps keep the main thread for events and render
//! somewhere else, and that is all this module is.
//!
//! ```text
//!   window thread                      render thread
//!   ─────────────                      ─────────────
//!   winit events                       ┌──▶ drain messages
//!   egui input + layout ──ToRender────▶│    pacer tick ─▶ upload ─▶ unpack
//!   (never blocks)                     │    blit + overlay
//!        ▲                             │    pre_present_notify
//!        │                             │      (waits on the window thread)
//!        │                             │    present  (blocks on vsync)
//!        └────FromRender::WantOverlay───┤    publish what the overlay shows
//!                                       └──▶ loop
//! ```
//!
//! Four properties this arrangement has to keep, and how:
//!
//! - **The window thread never waits for the render thread.** It sends and
//!   returns. The channel is unbounded, so a send cannot block even if the
//!   render thread is mid-present, and stopping is a handshake rather than
//!   a join — see [`RenderThread`], which is where V-02 is written down.
//! - **The render thread never waits for the window thread *for work*.**
//!   It asks for an overlay and renders with whatever it last received; a
//!   window thread that is busy (macOS runs its own nested loop while a
//!   window is being dragged or live-resized) costs a repeated overlay,
//!   not a stalled picture.
//!
//!   It does, however, wait on the window thread *for AppKit*, and that is
//!   not something this module gets to choose. Every pass calls
//!   [`Window::pre_present_notify`](winit::window::Window::pre_present_notify),
//!   which winit implements as a synchronous dispatch to the main thread
//!   because the window delegate lives there. So the window thread being
//!   *busy* is fine and the window thread being *stopped* is fatal, which
//!   is the whole of V-02 and the reason the property above is stated the
//!   way it is.
//! - **egui's texture deltas are applied exactly once.** Each delta is
//!   applied the moment it is drained, before anything can decide to skip
//!   a paint — the font atlas arrives in the first one and is never sent
//!   again. Superseded *geometry* is dropped freely; superseded deltas are
//!   not, which is what [`Textures`] guarantees even on the paths that
//!   drop a message unread.
//!
//! The receive side is untouched by any of this. A session hands frames to
//! a bounded newest-wins queue and never waits for whoever is reading it
//! (`lunalux-stream`'s `queue.rs`), so which thread the reader happens to
//! be on is not something the RX path can observe.

use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winit::window::Window;

use lunalux_stream::{SessionStatsSnapshot, Tick};

use crate::app::{letterbox, StreamDisplay, StreamView};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::compose::{TileSource, Words};
use crate::difference::{DifferenceDisplay, DifferencePass, DifferenceTile};
use crate::gpu::GpuContext;
use crate::gpu_timing::{GpuBudget, GpuTimer, Stage};
use crate::layout::Composition;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::resend::Resend;
use crate::snapshot::Snapshot;
use crate::source::{RunningSource, RunningSources};
use crate::unpack::{Unpacker, OUTPUT_FORMAT};
use crate::viewstats::SignalState;

/// This tool's half of the WGSL story: display plumbing, not shared pixel
/// math (see `unpack.rs` for the part that is).
const BLIT_WGSL: &str = include_str!("blit.wgsl");

/// How long to wait between passes while the compositor is giving us no
/// drawable. Slow enough to cost nothing, often enough that the frame
/// queue keeps being drained — a viewer that stopped listening would make
/// the session count evictions for as long as it stayed hidden.
///
/// It matters more here than it did on the event-loop thread: with no
/// drawable there is no present to block on, so nothing else paces this
/// loop at all.
const HIDDEN_PASS_INTERVAL: Duration = Duration::from_millis(100);

/// The slowest a half-rate window draws (MV-20), whatever its tiles'
/// rates: 30 times a second. A wall of 30 fps streams at half rate shows
/// each tile's picture at 15, but the window itself — its menu, its
/// cursor, its cards — still answers at 30.
const SLOWEST_WINDOW_PERIOD: Duration = Duration::from_nanos(33_333_333);

/// What the window thread sends the render thread.
pub enum ToRender {
    /// One pass of the overlay, already laid out and tessellated.
    Overlay {
        primitives: Vec<egui::ClippedPrimitive>,
        pixels_per_point: f32,
        textures: Textures,
    },
    /// The window's new size in physical pixels.
    Resized { width: u32, height: u32 },
    /// A new set of streams, and where they now go (MV-01).
    ///
    /// Sent when a controller patches a tile: the window stays open, and
    /// the set is a new snapshot of the same engine (MV-03). A stream the
    /// patch kept is the same `RunningSource`, and its tile and view follow
    /// it (MV-16), so a patch darkens only the tiles it changed.
    Rebind {
        sources: Arc<RunningSources>,
        composition: Arc<Composition>,
        views: Vec<StreamView>,
    },
    /// The wall's re-sends, replaced whole (MV-10): an output switched on,
    /// off, or reconfigured while the window stays up. The compositors are
    /// rebuilt here against the wall as it stands.
    Walls(Vec<Box<dyn crate::resend::WallSink>>),
    /// The wall's words at one raster (MV-09): the tiles' UMDs, laid out
    /// on the window thread by the painter the window's own UMDs use, at
    /// a re-send's raster, for this thread to paint and burn in.
    WallWords {
        raster: (u32, u32),
        primitives: Vec<egui::ClippedPrimitive>,
        textures: Textures,
    },
    /// The `s` key: write another snapshot.
    Snapshot,
    /// What the window shows, as a PNG, for whoever asked (MV-14: a
    /// wall's page, where a headless wall's picture is seen). Answered on
    /// the next pass, picture or not.
    SnapshotPng(Sender<Result<Vec<u8>, String>>),
    /// Finish the pass in flight and stop.
    Stop,
}

/// What the render thread sends the window thread, via the event loop's
/// proxy — so it arrives as an event rather than as a lock the window
/// thread would have to poll.
#[derive(Debug, Clone, Copy)]
pub enum FromRender {
    /// A pass is starting: the overlay it draws should be the current one.
    WantOverlay,
    /// A [`ToRender::Rebind`] has been applied, and this thread has let go
    /// of the streams it replaced. The window thread's cue that the old
    /// set can now be shut down — it holds the last reference to it.
    Rebound,
    /// The window's first frame has been presented (MV-26): its GPU device
    /// and pipelines exist and have drawn once. Sent once. The cue for a
    /// tool to open the streams it held back, so no stream is decoding
    /// while the renderer's GPU comes up.
    FirstFrame,
    /// The render thread has stopped and let go of everything it borrowed
    /// — the device, the surface, the window, the sessions — and its
    /// counters are waiting on the channel. Sent once, as the last thing
    /// this thread does, whatever ended the run: the deadline passed,
    /// every source ended, setup failed, or the window thread asked.
    ///
    /// This is the window thread's cue that it is now safe to stop
    /// pumping its run loop and tear down. Before it, the window thread
    /// must keep pumping — see [`RenderThread::request_stop`].
    Stopped,
}

/// egui's texture changes in transit, wrapped so that dropping them
/// unapplied cannot take the process down.
///
/// `epaint`'s own `Drop` panics on a delta that still holds entries, and
/// M3-05 is the record of what that costs here: the panic escapes through
/// `draw_rect`, a `nounwind` Objective-C callback boundary, and becomes an
/// `abort()`. Every message this crosses a channel in can be dropped
/// unread — the render thread stops, the channel closes mid-send — so the
/// guarantee is made structural instead of by inspection: this `Drop` runs
/// first and empties the delta, and `epaint`'s then finds nothing to
/// object to.
pub struct Textures(pub egui::epaint::textures::TexturesDelta);

impl Drop for Textures {
    fn drop(&mut self) {
        self.0.clear();
    }
}

/// Everything the render thread needs to start. Assembled on the window
/// thread, because a `winit` window and a `wgpu` surface for it can only
/// be made there; used from the render thread afterwards, which is what
/// `wgpu`'s `Send` types and winit's `Arc<Window>` are for.
///
/// **A headless wall has neither** (MV-14): `window` and `surface` are
/// `None`, and `surface_config` only describes the picture a snapshot
/// draws — its size and format. Nothing is presented, so nothing paces the
/// passes but their deadlines; the wall exists as its outputs.
pub struct RenderSetup {
    pub window: Option<Arc<Window>>,
    pub gpu: GpuContext,
    pub surface: Option<wgpu::Surface<'static>>,
    pub surface_config: wgpu::SurfaceConfiguration,
    pub sources: Arc<RunningSources>,
    /// Where each stream's picture goes (MV-01). A window with no layout
    /// of its own gets `Composition::in_order(Layout::grid(n), n)`, which
    /// is the grid the viewer has always drawn.
    pub composition: Arc<Composition>,
    /// One per stream, in the order the streams were given. Handed over
    /// here and handed back down a channel just before
    /// [`FromRender::Stopped`]: these counters are the run's report, so
    /// they outlive the thread that keeps them — and they come back by
    /// message rather than as a join value, because the window thread is
    /// not allowed to wait on this thread to collect them.
    pub views: Vec<StreamView>,
    pub snapshot: Option<Snapshot>,
    /// When to stop on our own, for a scripted run.
    pub deadline: Option<Instant>,
    /// Where each pass publishes what the overlay should say next.
    pub display: Arc<Mutex<Vec<StreamDisplay>>>,
    /// The same, for each difference tile (MV-12): one per `diff` line of
    /// the layout, in layout order.
    pub differences: Arc<Mutex<Vec<DifferenceDisplay>>>,
    /// The last second's GPU budget (MV-19), for the debug block.
    pub gpu_budget: Arc<Mutex<Option<GpuBudget>>>,
    /// The wall's switches, for the one of them this thread acts on: the
    /// rate (MV-20). `None` for a window that is not a wall, which runs at
    /// full rate.
    pub chrome: Option<Arc<crate::chrome::ChromeState>>,
    /// How to reach the window thread. Returns `false` once the event loop
    /// has gone away.
    pub notify: Box<dyn Fn(FromRender) -> bool + Send>,
    /// Where the composed wall goes, if anywhere — one entry per re-send.
    ///
    /// Empty for every window before MV-02. The sinks are built by the
    /// tool — it owns the codec, the SDP and the NMOS registration — and
    /// this thread only composes into the frames they hand out.
    pub walls: Vec<Box<dyn crate::resend::WallSink>>,
}

/// A running render thread, and the channels to and from it.
///
/// Nothing here ever blocks, and that is the whole point. V-02: the window
/// thread used to stop this thread by sending `Stop` and joining it, and
/// on macOS that is a two-way deadlock rather than a wait. Winit's
/// [`Window::pre_present_notify`](winit::window::Window::pre_present_notify)
/// — which every pass calls, because it is what tells AppKit a frame is
/// about to go up — reaches the window delegate with a *synchronous
/// dispatch to the main thread*. So a render thread mid-pass is waiting on
/// the main thread at the same moment a joining main thread is waiting on
/// it. A sample of the hung process showed exactly that: the main thread
/// in `_pthread_join`, the render thread in `__DISPATCH_WAIT_FOR_QUEUE__`
/// under `pre_present_notify`. The user saw a beachball.
///
/// The rule that falls out of it: **the window thread must keep pumping
/// its run loop until this thread says it has stopped.** So stopping is a
/// handshake, not a join — [`request_stop`](Self::request_stop), then back
/// to the run loop, then [`FromRender::Stopped`], then
/// [`counters`](Self::counters).
pub struct RenderThread {
    to_render: Sender<ToRender>,
    /// Where the render thread posts the counters back, immediately before
    /// [`FromRender::Stopped`]. One message, then the sender is dropped.
    counters: Receiver<Vec<StreamView>>,
}

impl RenderThread {
    /// Start rendering. The thread runs until
    /// [`request_stop`](Self::request_stop) or until it decides the run is
    /// over; either way it ends by saying [`FromRender::Stopped`].
    pub fn spawn(setup: RenderSetup) -> Result<Self, String> {
        let (to_render, messages) = mpsc::channel();
        let (counters_out, counters) = mpsc::channel();
        // The handle is deliberately dropped: nothing ever joins this
        // thread, and a handle kept around is an invitation to.
        std::thread::Builder::new()
            .name("viewer-render".into())
            .spawn(move || render_thread(setup, messages, &counters_out))
            .map_err(|e| format!("starting the render thread: {e}"))?;
        Ok(Self {
            to_render,
            counters,
        })
    }

    /// Tell the render thread something. Silently does nothing once the
    /// thread has stopped: every caller is on a path that is about to find
    /// that out anyway, and none of them can do anything about it.
    pub fn send(&self, message: ToRender) {
        let _ = self.to_render.send(message);
    }

    /// Ask the render thread to finish the pass in flight and stop, and
    /// return immediately.
    ///
    /// The caller must go back to servicing its run loop after this: the
    /// pass in flight may be waiting on the main thread to complete (see
    /// the type's own docs), so a caller that stopped pumping here would
    /// be waiting for a thread that is waiting for it. The stop arrives as
    /// [`FromRender::Stopped`].
    pub fn request_stop(&self) {
        self.send(ToRender::Stop);
    }

    /// Take back the per-stream counters, if the render thread has handed
    /// them over yet. Never blocks.
    ///
    /// `None` means the render thread has not reached the end of its run —
    /// so this is only ever the whole run's report when it is called after
    /// [`FromRender::Stopped`]. Callers that ask earlier are choosing to
    /// abandon the counters, which is a choice only the person closing the
    /// window gets to make for them.
    pub fn counters(&self) -> Option<Vec<StreamView>> {
        self.counters.try_recv().ok()
    }
}

/// The render thread's whole life: set up, loop, hand the counters back,
/// let go of everything, and only then say it has stopped.
///
/// That order is the contract [`FromRender::Stopped`] describes, and every
/// exit from this function goes through [`stopped`] to keep it.
fn render_thread(
    setup: RenderSetup,
    messages: Receiver<ToRender>,
    counters: &Sender<Vec<StreamView>>,
) {
    let RenderSetup {
        window,
        gpu,
        surface,
        surface_config,
        mut sources,
        composition,
        mut views,
        mut snapshot,
        deadline,
        display,
        differences,
        gpu_budget,
        chrome,
        notify,
        walls,
    } = setup;
    let mut state = match WindowState::new(
        window,
        gpu,
        surface,
        surface_config,
        composition,
        views.len(),
        walls,
    ) {
        Ok(state) => state,
        Err(error) => {
            lunalux_log::say!("viewer-dev: {error}");
            return stopped(counters, &notify, views, (), None, sources);
        }
    };

    let mut run_log = crate::runlog::RunLog::new(Instant::now());
    // When the next pass is due at half rate (MV-20), or always on a
    // headless wall (MV-14); `None` at full rate, where vsync paces the
    // loop.
    let mut next_pass: Option<Instant> = None;

    // The window thread has nothing to draw yet; ask before the first
    // pass rather than after it, so the first picture arrives with its
    // overlay instead of a frame later.
    notify(FromRender::WantOverlay);
    let mut said_first_frame = false;

    loop {
        let stop = state.drain(&messages, &mut snapshot, &mut sources, &mut views, &notify);
        if stop {
            break;
        }

        let began = Instant::now();
        // MV-20: the wall's rate, followed every pass — by each tile's
        // session (which drops the frames in between before placing a
        // byte of them), its pacers and its counters. A patched-in tile
        // takes it on the pass it arrives.
        let stride = chrome.as_ref().map_or(1, |chrome| chrome.frame_stride());
        // MV-12: the wall's difference gain and PSNR switch.
        let subtract = chrome.as_ref().map_or((1, true), |chrome| {
            (chrome.difference_gain(), chrome.difference_psnr())
        });
        state.pass(&sources, &mut views, snapshot.as_mut(), stride, subtract);
        publish(&display, &sources, &views);
        match differences.lock() {
            Ok(mut slot) => slot.clone_from(&state.difference_display),
            Err(poisoned) => poisoned.into_inner().clone_from(&state.difference_display),
        }
        // MV-19: once a second, what the GPU spent on this window's passes
        // — to the run log and the debug block.
        if let Some(budget) = state.timer.tick(Instant::now()) {
            budget.log();
            match gpu_budget.lock() {
                Ok(mut slot) => *slot = Some(budget),
                Err(poisoned) => *poisoned.into_inner() = Some(budget),
            }
        }
        // L-01: one line a second per stream, and the transitions between
        // them. With `--log` off this is one relaxed atomic load per pass.
        run_log.tick(sources.streams(), &views, Instant::now());
        notify(FromRender::WantOverlay);
        if !said_first_frame && state.presented > 0 {
            said_first_frame = true;
            notify(FromRender::FirstFrame);
        }

        // Two things end a run without the user: a non-looping replay
        // running out, and a `--duration` deadline. With several streams
        // it takes *every* one of them ending to close the window — one
        // capture reaching its end is not a reason to stop showing the
        // others.
        //
        // **Only a replay can run out** (V-05). A live stream whose
        // session stopped was unrouted: the patch that removed it stops
        // its session before this thread has swapped to the set without
        // it, so for a moment the wall's last tile reads as disconnected.
        // Counting that as "every source ended" is what closed a wall the
        // moment its last tile was unrouted. A window with nothing to show
        // shows NO SIGNAL; only the operator closes it.
        let sources_ended = every_source_ran_out(&sources)
            && views.iter().any(|view| view.stats.frames_shown() > 0);
        let time_up = deadline.is_some_and(|at| Instant::now() >= at);
        if sources_ended || time_up {
            break;
        }

        // With no drawable there was no present, so nothing paced this
        // pass. Frames still have to come off the queue — the session
        // must not count evictions because its consumer stopped listening
        // — but there is no reason to do it at vsync when nothing is
        // visible.
        let period = state.window_period(stride, &sources);
        if state.no_drawable {
            std::thread::sleep(HIDDEN_PASS_INTERVAL);
            next_pass = None;
        } else if let Some(period) = period {
            // MV-20: at half rate the window draws every other vsync. At
            // that rate there are drawables to spare, so nothing blocks
            // and the loop keeps its own time: each pass is due one period
            // after the last was *due*, not after it began, so the rate
            // holds at the period's on average whatever a pass costs. A
            // loop that fell a whole period behind starts counting again
            // from now rather than running a burst to catch up.
            let now = Instant::now();
            let due = match next_pass {
                Some(due) if due + period > now => due + period,
                _ => began + period,
            };
            next_pass = Some(due);
            if due > now {
                std::thread::sleep(due - now);
            }
        } else {
            next_pass = None;
        }
    }

    // S-01: a glitch the run ended in the middle of still belongs in the
    // file, so the watches are emptied before the log is closed.
    run_log.finish(Instant::now());
    if let Some(budget) = state.timer.whole_run() {
        lunalux_log::say!("viewer-dev: {}", budget.line());
    }

    // Anything still in flight is dropped here rather than by the channel
    // going away with the thread: `Textures` makes that safe wherever it
    // happens, and doing it in one place says so out loud.
    drain_remaining(&messages);
    let window = state.window.clone();
    stopped(counters, &notify, views, state, window, sources)
}

/// [`WindowState::window_period`] on plain values: `None` at full rate.
fn window_period(
    stride: u32,
    rates: impl IntoIterator<Item = lunalux_sdp::model::Rational>,
    outputs: impl IntoIterator<Item = Option<Duration>>,
) -> Option<Duration> {
    if stride <= 1 {
        return None;
    }
    Some(paced_period(stride, rates, outputs))
}

/// How long a pass takes when the loop keeps its own time rather than
/// presenting at vsync: at half rate (MV-20), and on a headless wall at
/// every rate (MV-14), which has no vsync to present at.
///
/// `stride` of the fastest tile's frame period, never slower than
/// [`SLOWEST_WINDOW_PERIOD`], and never slower than an output that sends
/// faster — an output is composed on a pass.
fn paced_period(
    stride: u32,
    rates: impl IntoIterator<Item = lunalux_sdp::model::Rational>,
    outputs: impl IntoIterator<Item = Option<Duration>>,
) -> Duration {
    let fastest = rates
        .into_iter()
        .filter(|rate| rate.num > 0 && rate.den > 0)
        .map(|rate| Duration::from_secs_f64(f64::from(rate.den) / f64::from(rate.num)))
        .min()
        // A wall with nothing on it, or nothing declared: a 60 Hz one.
        .unwrap_or(Duration::from_nanos(16_666_667));
    let mut period = (fastest * stride.max(1)).min(SLOWEST_WINDOW_PERIOD);
    for output in outputs.into_iter().flatten() {
        period = period.min(output);
    }
    period
}

/// For each stream of `fresh`, where the very same stream was in `old`
/// (MV-16): `None` for a stream the patch started.
///
/// Identity, not equality. Two tiles showing one source have equal specs
/// and two sessions, and a patch keeps each tile's own (MV-03); the tile
/// that follows must be that session's, not merely one showing the same
/// thing. Each old stream is taken once.
fn carried<T>(old: &[Arc<T>], fresh: &[Arc<T>]) -> Vec<Option<usize>> {
    let mut taken = vec![false; old.len()];
    fresh
        .iter()
        .map(|stream| {
            let at = old
                .iter()
                .enumerate()
                .position(|(i, was)| !taken[i] && Arc::ptr_eq(was, stream))?;
            taken[at] = true;
            Some(at)
        })
        .collect()
}

/// One entry per fresh stream: the old entry `from` names, or else the
/// next of `fresh` (MV-16). What is not carried is dropped.
fn follow<T>(old: Vec<T>, from: &[Option<usize>], fresh: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut old: Vec<Option<T>> = old.into_iter().map(Some).collect();
    from.iter()
        .zip(fresh)
        .map(|(at, fresh)| at.and_then(|i| old.get_mut(i)?.take()).unwrap_or(fresh))
        .collect()
}

/// MV-12: the difference tiles of `fresh`'s layout, keeping each one
/// `old` already had — same tile, same inputs — with what it holds, unless
/// the patch put a different stream in one of its two inputs.
///
/// `from` is [`carried`]'s: for each fresh stream, the old stream it is.
fn carry_differences(
    old: Vec<DifferenceTile>,
    was: &Composition,
    fresh: &Composition,
    from: &[Option<usize>],
) -> Vec<DifferenceTile> {
    let mut old: Vec<Option<DifferenceTile>> = old.into_iter().map(Some).collect();
    DifferenceTile::all_of(fresh)
        .into_iter()
        .map(|new| {
            let same = |held: &DifferenceTile| {
                held.tile == new.tile
                    && held.sources() == new.sources()
                    && was.layout().tiles().get(held.tile).map(|tile| tile.key())
                        == fresh.layout().tiles().get(new.tile).map(|tile| tile.key())
            };
            let Some(mut kept) = old
                .iter_mut()
                .find(|held| held.as_ref().is_some_and(same))
                .and_then(Option::take)
            else {
                return new;
            };
            let (a, b) = kept.sources();
            for place in [a, b] {
                // The stream now in that input is the one that was there.
                let stayed = fresh.stream_in_place(place).is_some_and(|stream| {
                    from.get(stream).copied().flatten() == was.stream_in_place(place)
                });
                if !stayed {
                    kept.forget(place);
                }
            }
            kept
        })
        .collect()
}

/// Whether every stream in this set has run out on its own — the rule
/// that closes a window without anybody asking.
///
/// Only a capture replayed once can run out ([`RunningSource`]'s
/// `ends_on_its_own`). A live stream that stopped was unrouted or lost,
/// and either way the window stays up and says NO SIGNAL (V-05). An empty
/// set has nothing that could have run out, so it never has.
pub(crate) fn every_source_ran_out(sources: &RunningSources) -> bool {
    !sources.is_empty()
        && sources
            .streams()
            .iter()
            .all(|stream| stream.ends_on_its_own() && !stream.frames().is_connected())
}

/// The one way this thread ends: hand the counters back, let go of
/// everything borrowed from the window thread, and only then say so.
///
/// The order matters, and it is the whole of V-02's fix on this side:
///
/// - **Counters first.** They travel by channel rather than as a join
///   value precisely so that the window thread can collect them the
///   instant it hears, without waiting on this thread for anything.
/// - **Then let go.** `state` holds the GPU device, the surface and a
///   reference to the window; `sources` holds the sessions. Releasing them
///   here means it happens while the window thread is still pumping its
///   run loop and can service whatever AppKit wants done on the main
///   thread on the way — a `wgpu` surface and a `winit` window both being
///   things that may ask.
/// - **The window last, and outside the GPU lock** (TEST-06). A render
///   thread that misses the window thread's 500 ms grace (`STOP_GRACE`)
///   is closed without: the window thread stops pumping and the tool
///   tears down, and on macOS
///   that teardown takes the GPU lock (a codec library's `dlclose`). If
///   this thread then dropped the last reference to the window while it
///   held the lock, winit would wait on the main thread to close it, the
///   main thread would wait on the lock, and the wall would hang until its
///   10 s backstop — leaving its outputs on the node. So `window` is held
///   apart from `state` and let go after the lock is released: a close
///   that still waits on a main thread which has stopped pumping then
///   holds nothing anyone else needs.
/// - **Then say `Stopped`.** After it, the window thread is entitled to
///   stop pumping, drop its own window and end the process, so nothing
///   this thread still needs may be outstanding when it is sent.
fn stopped<S>(
    counters: &Sender<Vec<StreamView>>,
    notify: &impl Fn(FromRender) -> bool,
    views: Vec<StreamView>,
    state: S,
    window: Option<Arc<Window>>,
    sources: Arc<RunningSources>,
) {
    // A window thread that has already given up on us (it timed out
    // waiting, or the loop is gone) leaves nobody to receive these; the
    // counters are then simply lost, which is what the timeout chose.
    let _ = counters.send(views);
    // The tiles stop decoding before the window's GPU goes (MV-26): its
    // tear-down stalls every decode still working.
    sources.stop_receiving();
    // The window's GPU device and surface go under the process's GPU lock
    // (LX-12): a decoder starting for a route that arrived as the window
    // closed must not create its instance while this one is torn down.
    {
        let _gpu = lunalux_codec_host::gpu_start_up();
        drop(state);
    }
    drop(window);
    drop(sources);
    notify(FromRender::Stopped);
}

/// Read off everything the channel still holds, so nothing is dropped by
/// accident on the way out.
fn drain_remaining(messages: &Receiver<ToRender>) {
    while messages.try_recv().is_ok() {}
}

/// Publish what the next overlay should say.
///
/// The session snapshot travels with the display's own counters, rather
/// than being read again on the window thread, so that the estimate the
/// display paced against and the estimate the overlay reports are the same
/// estimate — the picture and the numbers explaining it must not drift
/// apart just because two threads read the same atomics at two moments.
fn publish(display: &Mutex<Vec<StreamDisplay>>, sources: &RunningSources, views: &[StreamView]) {
    let published: Vec<StreamDisplay> = sources
        .streams()
        .iter()
        .zip(views)
        .map(|(stream, view)| StreamDisplay {
            session: stream.stats(),
            stats: view.stats.clone(),
            pacing: view.pacing(),
            signal: view.signal,
        })
        .collect();
    // Poisoning is ignored for the same reason the frame queue ignores it:
    // what is behind the lock is a snapshot with no invariant a panicking
    // reader could have broken, and a viewer that stopped drawing because
    // its overlay thread tripped would be a worse failure than a stale
    // number.
    match display.lock() {
        Ok(mut slot) => *slot = published,
        Err(poisoned) => *poisoned.into_inner() = published,
    }
}

/// One stream's cell of the grid: everything the picture it shows needs,
/// allocated when that stream's first frame says what geometry to allocate
/// for.
struct Tile {
    /// `None` until the first frame says what geometry to allocate for.
    unpacker: Option<Unpacker>,
    /// A compressed stream's GPU planes, imported into this window (LX-09).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    planes: crate::planar_view::TilePlanes,
    /// Rebuilt whenever this tile's texture is (re)allocated.
    bind_group: Option<wgpu::BindGroup>,
    /// Whether a frame has ever been unpacked into this tile, i.e. whether
    /// its texture holds a picture at all.
    has_picture: bool,
    /// Whether that picture is shown (MV-23): its stream is Live by the
    /// display's rule this pass. A texture whose stream has gone quiet
    /// still holds the last frame, and that frame is never put up — the
    /// tile is black, in the window and on the wire, until a new one comes.
    live: bool,
    /// MV-19: a raw frame's pool buffers, wrapped for the GPU, so the
    /// frame is copied to the tile on the GPU from where it was received
    /// rather than by the render thread.
    #[cfg(target_os = "macos")]
    host: crate::host_frames::HostBuffers,
}

impl Tile {
    fn new() -> Self {
        Self {
            unpacker: None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            planes: crate::planar_view::TilePlanes::new(),
            bind_group: None,
            has_picture: false,
            live: false,
            #[cfg(target_os = "macos")]
            host: crate::host_frames::HostBuffers::new(),
        }
    }
}

/// The fullscreen pass that puts an unpacked texture on screen. One of
/// these however many streams there are: the pipeline, its layout and the
/// sampler do not depend on which picture is being drawn, only the bind
/// group does, and that lives on the [`Tile`].
struct Blit {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

/// Everything the render thread owns: the surface, the device, one tile
/// per stream, and the geometry egui last handed over.
struct WindowState {
    /// `None` on a headless wall (MV-14), with `surface`.
    window: Option<Arc<Window>>,
    gpu: GpuContext,
    surface: Option<wgpu::Surface<'static>>,
    /// The surface's configuration, or on a headless wall the size and
    /// format a snapshot is drawn at.
    surface_config: wgpu::SurfaceConfiguration,
    /// One per stream, in the same order.
    tiles: Vec<Tile>,
    /// Which tile of the layout each stream draws into (MV-01).
    composition: Arc<Composition>,
    blit: Blit,
    /// The GPU consumer's conversion pass (LX-09).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    planar: crate::planar_view::PlanarPass,
    egui_renderer: egui_wgpu::Renderer,
    /// The most recent overlay geometry, redrawn as-is on any pass the
    /// window thread did not manage to send a new one for.
    overlay: Vec<egui::ClippedPrimitive>,
    pixels_per_point: f32,
    /// Texture ids egui has finished with, released after the paint that
    /// might still have referenced them.
    freed: Vec<egui::TextureId>,
    /// Set when the compositor hands out no drawable: the window is
    /// occluded by another, minimised, or the surface timed out. Cleared on
    /// the next successful acquire.
    no_drawable: bool,
    /// Frames presented so far (MV-26): the first is what
    /// [`FromRender::FirstFrame`] reports.
    presented: u64,
    /// The walls on their way out as streams of their own, one per
    /// re-send the tool asked for. Empty is every caller before MV-02 and
    /// `lunalux-multiview` with neither re-send, and costs nothing.
    ///
    /// Built on macOS and Linux (LX-11), like `compose_wall` below and for
    /// the same reason: elsewhere there is no re-send to hold, and `new`
    /// refuses the sinks rather than storing ones nothing will ever read.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    resends: Vec<Resend>,
    /// What paints the wall's words, and what it was last given (MV-09).
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    words: WallWords,
    /// What each stage of a pass costs the GPU (MV-19).
    timer: GpuTimer,
    /// MV-12: the layout's difference tiles, in layout order, and what
    /// each showed on the last pass.
    differences: Vec<DifferenceTile>,
    difference_pass: DifferencePass,
    difference_display: Vec<DifferenceDisplay>,
    /// PNG snapshots asked for since the last pass (MV-14).
    png_wanted: Vec<Sender<Result<Vec<u8>, String>>>,
}

/// The wall's words on this thread: their own egui renderer — their own
/// font atlas, laid out by their own context on the window thread, so its
/// texture ids are not the window's — and the newest layout per raster.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct WallWords {
    renderer: egui_wgpu::Renderer,
    by_raster: Vec<((u32, u32), Layout)>,
    freed: Vec<egui::TextureId>,
    /// Counts changes of words, across every raster: a wall's painted
    /// texture is current while it holds the version its raster is at.
    versions: u64,
}

/// One raster's words (MV-19): what egui laid out, which version of the
/// words that is, and the 8x8 blocks it covers.
#[cfg(any(target_os = "macos", target_os = "linux"))]
struct Layout {
    primitives: Vec<egui::ClippedPrimitive>,
    version: u64,
    blocks: Vec<u32>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl WallWords {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            renderer: egui_wgpu::Renderer::new(
                device,
                crate::compose::OVERLAY_FORMAT,
                egui_wgpu::RendererOptions::default(),
            ),
            by_raster: Vec::new(),
            freed: Vec::new(),
            versions: 0,
        }
    }

    /// Take a new layout for `raster`, and the texture changes it came
    /// with.
    fn take(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        raster: (u32, u32),
        primitives: Vec<egui::ClippedPrimitive>,
        textures: &egui::epaint::textures::TexturesDelta,
    ) {
        #[allow(clippy::iter_over_hash_type)]
        for (id, deltas) in &textures.set {
            for delta in deltas {
                self.renderer.update_texture(device, queue, *id, delta);
            }
        }
        self.freed.extend(textures.free.iter().copied());
        // MV-19: the window lays the words out every pass, and they are
        // nearly always what they were. Only a change — a new layout, or
        // new glyphs in the atlas — is a new version, and only a new
        // version is painted.
        let held = self.by_raster.iter().position(|(at, _)| *at == raster);
        let changed = !textures.set.is_empty()
            || held.is_none_or(|i| !same_words(&self.by_raster[i].1.primitives, &primitives));
        if !changed {
            return;
        }
        self.versions += 1;
        let layout = Layout {
            blocks: words_blocks_of(&primitives, raster),
            primitives,
            version: self.versions,
        };
        match held {
            Some(i) => self.by_raster[i].1 = layout,
            None => self.by_raster.push((raster, layout)),
        }
    }

    /// The newest version of the words at `raster`, and their blocks.
    fn current(&self, raster: (u32, u32)) -> Option<(u64, &[u32])> {
        self.by_raster
            .iter()
            .find(|(at, _)| *at == raster)
            .map(|(_, layout)| (layout.version, layout.blocks.as_slice()))
    }

    /// Paint the newest words for `raster` into `target`, cleared first.
    /// `false` when there are none yet — the window has not laid any out.
    fn paint(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        raster: (u32, u32),
        target: &wgpu::TextureView,
        timer: &GpuTimer,
    ) -> bool {
        let Some(primitives) = self
            .by_raster
            .iter()
            .find(|(at, _)| *at == raster)
            .map(|(_, layout)| &layout.primitives)
        else {
            return false;
        };
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [raster.0, raster.1],
            pixels_per_point: 1.0,
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("wall words"),
        });
        let jobs = self
            .renderer
            .update_buffers(device, queue, &mut encoder, primitives, &screen);
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("wall words"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            // Transparent: what nothing is painted on
                            // leaves the picture alone.
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: timer.render(Stage::WordsPaint),
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            self.renderer.render(&mut pass, primitives, &screen);
        }
        queue.submit(jobs.into_iter().chain([encoder.finish()]));
        true
    }

    /// Release what egui has finished with, after the paints that might
    /// have used it.
    fn release(&mut self) {
        for id in self.freed.drain(..) {
            self.renderer.free_texture(&id);
        }
    }
}

impl WindowState {
    fn new(
        window: Option<Arc<Window>>,
        gpu: GpuContext,
        surface: Option<wgpu::Surface<'static>>,
        surface_config: wgpu::SurfaceConfiguration,
        composition: Arc<Composition>,
        streams: usize,
        walls: Vec<Box<dyn crate::resend::WallSink>>,
    ) -> Result<Self, String> {
        let format = surface_config.format;
        // Built here rather than on the window thread because it wants the
        // device, and refused loudly rather than silently: a tool that
        // asked for a re-send and got a window with no re-send in it would
        // look like it was working.
        let differences = DifferenceTile::all_of(&composition);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let resends = {
            let mut built = Vec::with_capacity(walls.len());
            for sink in walls {
                match Resend::new(&gpu.device, sink, streams.max(1) + differences.len()) {
                    Ok(resend) => {
                        let (width, height) = resend.raster();
                        lunalux_log::say!(
                            "lunalux-multiview: composing the wall at {width}x{height}, 4:4:4 \
                             10-bit planar, straight into the sender's surfaces"
                        );
                        built.push(resend);
                    }
                    Err(e) => return Err(format!("the wall cannot be composed: {e}")),
                }
            }
            built
        };
        // The same refusal, for the platform that has no compositor at all
        // (ADR 0025). A caller that asked for a re-send and got a window
        // without one would look like it was working — which is the thing
        // the Darwin branch above is careful not to do, and it would be a
        // strange kind of portability to be honest on one leg only.
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        if !walls.is_empty() {
            return Err(
                "the wall cannot be composed: re-send needs a platform surface to compose \
                 into, an IOSurface (ADR 0025) or a dma-buf (LX-11), and this platform has \
                 neither"
                    .to_string(),
            );
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let words = WallWords::new(&gpu.device);
        let blit = Blit::new(&gpu.device, format);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let planar = crate::planar_view::PlanarPass::new(&gpu.device);
        let egui_renderer =
            egui_wgpu::Renderer::new(&gpu.device, format, egui_wgpu::RendererOptions::default());
        let timer = GpuTimer::new(&gpu.device, &gpu.queue);
        let difference_pass = DifferencePass::new(&gpu.device);
        Ok(Self {
            window,
            gpu,
            surface,
            surface_config,
            tiles: (0..streams.max(1)).map(|_| Tile::new()).collect(),
            composition,
            blit,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            planar,
            egui_renderer,
            overlay: Vec::new(),
            pixels_per_point: 1.0,
            freed: Vec::new(),
            no_drawable: false,
            presented: 0,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            words,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            resends,
            timer,
            differences,
            difference_pass,
            difference_display: Vec::new(),
            png_wanted: Vec::new(),
        })
    }

    /// Take everything the window thread has said since the last pass.
    /// Returns whether it asked us to stop.
    ///
    /// `sources` and `views` are the run's, not this struct's, because
    /// they outlive the window state; a [`ToRender::Rebind`] swaps them
    /// here so that the change lands between two passes rather than
    /// halfway through one.
    fn drain(
        &mut self,
        messages: &Receiver<ToRender>,
        snapshot: &mut Option<Snapshot>,
        sources: &mut Arc<RunningSources>,
        views: &mut Vec<StreamView>,
        notify: &impl Fn(FromRender) -> bool,
    ) -> bool {
        loop {
            match messages.try_recv() {
                Ok(ToRender::Overlay {
                    primitives,
                    pixels_per_point,
                    textures,
                }) => {
                    // Applied here, not at paint time: a pass that turns
                    // out to have nothing to draw into still has to
                    // consume this, or the atlas that arrived in it is
                    // lost and every later overlay renders from a texture
                    // that was never filled in.
                    self.apply(&textures.0);
                    self.overlay = primitives;
                    self.pixels_per_point = pixels_per_point;
                }
                Ok(ToRender::Resized { width, height }) => self.resize(width, height),
                Ok(ToRender::Rebind {
                    sources: fresh,
                    composition,
                    views: fresh_views,
                }) => {
                    // MV-16: a patch touches only its own tile, here as in
                    // the receive path (MV-03). A stream the patch kept is
                    // the very same `RunningSource` in the new set, so its
                    // tile — texture, last picture, wrapped pool buffers —
                    // and its view — pacer, last frame, counters — follow
                    // it to wherever it now sits. Only a stream that is new
                    // starts from nothing. Following the stream, not the
                    // slot, is what keeps a tile's wrapped buffers naming
                    // its own pool. Nothing held for the GPU is released
                    // here: a frame being copied is owned by its
                    // `on_submitted_work_done`, not by the tile.
                    let from = carried(sources.streams(), fresh.streams());
                    let kept = from.iter().flatten().count();
                    if kept < from.len() || from.len() < sources.len() {
                        lunalux_log::say!(
                            "lunalux-view: a patch kept {kept} tile(s) as they were, started {} \
                             and took off {}",
                            from.len() - kept,
                            sources.len() - kept
                        );
                    }
                    self.tiles = follow(
                        std::mem::take(&mut self.tiles),
                        &from,
                        from.iter().map(|_| Tile::new()),
                    );
                    if self.tiles.is_empty() {
                        self.tiles.push(Tile::new());
                    }
                    let fresh_views = follow(std::mem::take(views), &from, fresh_views);
                    self.differences = carry_differences(
                        std::mem::take(&mut self.differences),
                        &self.composition,
                        &composition,
                        &from,
                    );
                    // Every compose bind group is by stream index, and a
                    // kept tile may have moved, so they are all rebuilt on
                    // the next pass from the tiles as they now stand. That
                    // costs no picture: a kept tile still has one, and is
                    // composed from it straight away. The wall keeps
                    // re-sending across a patch — a multiviewer being
                    // routed to must not drop off the network while it
                    // happens.
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    for resend in self.resends.iter_mut() {
                        resend.rebind(
                            &self.gpu.device,
                            fresh_views.len().max(1) + self.differences.len(),
                        );
                    }
                    self.composition = composition;
                    *views = fresh_views;
                    // The old engine's last reference on this thread goes
                    // here. The window thread still holds one, so nothing
                    // is torn down on the render thread — the destructor
                    // joins receive threads, and a pass is not the place
                    // to do that.
                    *sources = fresh;
                    notify(FromRender::Rebound);
                }
                Ok(ToRender::Walls(sinks)) => {
                    let slots = views.len().max(1) + self.differences.len();
                    self.replace_walls(sinks, slots);
                }
                Ok(ToRender::WallWords {
                    raster,
                    primitives,
                    textures,
                }) => {
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    self.words.take(
                        &self.gpu.device,
                        &self.gpu.queue,
                        raster,
                        primitives,
                        &textures.0,
                    );
                    // Nowhere to burn them in without a compositor.
                    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                    let _ = (raster, primitives);
                    drop(textures);
                }
                Ok(ToRender::Snapshot) => {
                    if let Some(snapshot) = snapshot.as_mut() {
                        snapshot.retrigger();
                    }
                }
                Ok(ToRender::SnapshotPng(reply)) => self.png_wanted.push(reply),
                Ok(ToRender::Stop) => return true,
                // The window thread has gone without saying so, which
                // means the process is on its way out: stop.
                Err(TryRecvError::Disconnected) => return true,
                Err(TryRecvError::Empty) => return false,
            }
        }
    }

    /// Swap the re-sends for `sinks` (MV-10).
    ///
    /// The old ones go first, frames in flight and all: the tool stopped
    /// them wanting frames before it sent this, and keeps what they were
    /// feeding alive until after, so nothing they held is torn down under
    /// the GPU. A sink whose compositor cannot be built is said and
    /// skipped rather than taking the window down with it — the operator
    /// asked for an output, not for the picture to go.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn replace_walls(&mut self, sinks: Vec<Box<dyn crate::resend::WallSink>>, streams: usize) {
        self.resends.clear();
        for sink in sinks {
            match Resend::new(&self.gpu.device, sink, streams.max(1)) {
                Ok(resend) => {
                    let (width, height) = resend.raster();
                    lunalux_log::say!(
                        "lunalux-multiview: composing the wall at {width}x{height}, 4:4:4 10-bit \
                         planar, straight into the sender's surfaces"
                    );
                    self.resends.push(resend);
                }
                Err(e) => lunalux_log::say!("lunalux-multiview: the wall cannot be composed: {e}"),
            }
        }
    }

    /// The same, where there is no compositor to build (ADR 0025): said,
    /// not silently dropped.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn replace_walls(&mut self, sinks: Vec<Box<dyn crate::resend::WallSink>>, _streams: usize) {
        if !sinks.is_empty() {
            lunalux_log::say!(
                "lunalux-multiview: the wall cannot be composed: re-send needs a platform \
                 surface to compose into, an IOSurface (ADR 0025) or a dma-buf (LX-11)"
            );
        }
    }

    /// Apply one overlay pass's texture changes, keeping its releases for
    /// after the next paint.
    fn apply(&mut self, textures: &egui::epaint::textures::TexturesDelta) {
        // Iteration order does not matter: each entry is an independent
        // upload to its own texture.
        #[allow(clippy::iter_over_hash_type)]
        for (id, deltas) in &textures.set {
            for delta in deltas {
                self.egui_renderer
                    .update_texture(&self.gpu.device, &self.gpu.queue, *id, delta);
            }
        }
        #[allow(clippy::iter_over_hash_type)]
        for id in &textures.free {
            self.freed.push(*id);
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            // Minimised: a zero-sized surface is not configurable, and
            // there is nothing to draw anyway.
            return;
        }
        if (self.surface_config.width, self.surface_config.height) == (width, height) {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        if let Some(surface) = self.surface.as_ref() {
            surface.configure(&self.gpu.device, &self.surface_config);
        }
    }

    /// Whether any tile holds a picture — what `--snapshot` waits for.
    fn has_picture(&self) -> bool {
        self.tiles.iter().any(|tile| tile.has_picture)
    }

    /// What egui's geometry was laid out against, corrected to the surface
    /// this pass will actually paint into.
    ///
    /// The window thread lays the overlay out against the size winit told
    /// it, and a resize reaches the two threads at two moments; taking the
    /// pixel size from the surface we are about to render into means a
    /// scissor rectangle can never fall outside it, which is a validation
    /// error rather than a cosmetic one.
    fn screen(&self) -> egui_wgpu::ScreenDescriptor {
        egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.surface_config.width, self.surface_config.height],
            pixels_per_point: self.pixels_per_point,
        }
    }

    /// One pass: choose what each stream shows, put it on the GPU, paint
    /// the window, present.
    fn pass(
        &mut self,
        sources: &RunningSources,
        views: &mut [StreamView],
        mut snapshot: Option<&mut Snapshot>,
        stride: u32,
        (gain, psnr): (u32, bool),
    ) {
        let now = Instant::now();
        self.timer.begin_frame();
        // MV-12: the frames each difference tile's two tiles show this
        // pass, held once the pass's verdicts are in.
        let mut shown: Vec<(usize, u32)> = Vec::new();
        // One snapshot of each session per pass, shared by that stream's
        // pacer and by what gets published for the overlay.
        let sessions: Vec<SessionStatsSnapshot> =
            sources.streams().iter().map(|s| s.stats()).collect();
        for (index, (stream, view)) in sources.streams().iter().zip(views.iter_mut()).enumerate() {
            if sessions[index].frame_stride.max(1) != stride {
                stream.set_frame_stride(stride);
            }
            view.set_frame_stride(stride);
            view.stats.record_redraw(now);
            view.pacer.update(&sessions[index].rate);
            view.gpu_pacer.update(&sessions[index].rate);
            let differenced = self
                .composition
                .place_of_stream(index)
                .is_some_and(|place| {
                    self.differences
                        .iter()
                        .any(|difference| difference.reads(place))
                });
            if let Some(rtp) =
                self.advance_picture(index, stream, view, now, sources.audio(), differenced)
            {
                if differenced {
                    shown.push((index, rtp));
                }
            }
            // MV-23: judged after this pass's frame, if there was one, so a
            // frame that has just come is shown at once; on frames that
            // have *arrived*, so a pass that came late does not black a
            // stream that is fine; and once for the pass, so the window,
            // the wall's outputs and the words all go by the same verdict.
            view.stats
                .record_arrivals(sessions[index].frames_assembled(), now);
            view.signal = view.stats.signal(now);
            // TOOL-09: the same verdict, counted for the receiver's report,
            // with whether frames were still arriving — "nothing came" and
            // "it came and was not drawn" have different causes.
            let arrivals_fresh = view.stats.last_arrival_at().is_some_and(|at| {
                now.saturating_duration_since(at)
                    <= crate::viewstats::no_picture_after(view.stats.shown_period())
            });
            stream.picture().observe(view.signal, arrivals_fresh, now);
            let tile = &mut self.tiles[index];
            tile.live = tile.has_picture && view.signal == SignalState::Live;
        }
        self.subtract(&shown, gain, psnr, now);

        // MV-02: the wall goes out before the window's own draw is
        // queued, so the compose sits at the head of the queue rather
        // than behind a present that is waiting on vsync. The re-send's
        // rate is the window's pass rate, which is what "at the wall's
        // rate" means for a wall.
        self.compose_wall();

        // The snapshot renders the same scene into a texture of its own
        // rather than copying the swapchain. That costs one extra pass on
        // the rare frames it happens, and buys a `--snapshot` that works
        // when the compositor is handing out no drawable at all — a window
        // behind another window, a minimised window, a machine with no
        // display attached. What is written is what the viewer draws,
        // which is the thing worth checking.
        if snapshot.as_mut().is_some_and(|s| s.due(self.has_picture())) {
            let snapshot = snapshot.as_mut().expect("just checked");
            match self.render_snapshot(snapshot.path()) {
                Ok(()) => lunalux_log::say!("viewer-dev: wrote {}", snapshot.path().display()),
                Err(e) => lunalux_log::say!("viewer-dev: {e}"),
            }
            snapshot.mark_taken();
        }
        if !self.png_wanted.is_empty() {
            let png = self.snapshot_png();
            for reply in self.png_wanted.drain(..) {
                let _ = reply.send(png.clone());
            }
        }

        // A headless wall (MV-14) has nothing to present: its picture is
        // its outputs, composed above, and its snapshots.
        if self.surface.is_some() {
            self.present();
        } else {
            // MV-26 starts a wall's tiles on its first presented pass; a
            // headless pass has drawn everything it ever will by now.
            self.presented += 1;
        }

        // Releases happen after the paint that might still have referenced
        // them, and on every outcome above — including the ones with
        // nothing to paint into, whose primitives referenced nothing new.
        for id in self.freed.drain(..) {
            self.egui_renderer.free_texture(&id);
        }
        self.timer.end_frame(&self.gpu.device, &self.gpu.queue);
    }

    /// Paint the window and present it. Only for a window: a headless wall
    /// has no surface.
    fn present(&mut self) {
        let Some(surface) = self.surface.as_ref() else {
            return;
        };
        use wgpu::CurrentSurfaceTexture as Acquired;
        match surface.get_current_texture() {
            Acquired::Success(frame) | Acquired::Suboptimal(frame) => {
                self.no_drawable = false;
                let view = frame
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());

                let mut encoder =
                    self.gpu
                        .device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("viewer redraw"),
                        });
                let egui_jobs = self.prepare_overlay(&mut encoder);
                self.draw_scene(&mut encoder, &view, self.timer.render(Stage::Window));

                self.gpu
                    .queue
                    .submit(egui_jobs.into_iter().chain([encoder.finish()]));
                if let Some(window) = self.window.as_ref() {
                    window.pre_present_notify();
                }
                self.gpu.queue.present(frame);
                self.presented += 1;
            }
            // Lost and outdated surfaces happen on resize and on display
            // changes; reconfiguring and skipping this pass is the whole
            // recovery.
            Acquired::Lost | Acquired::Outdated => {
                surface.configure(&self.gpu.device, &self.surface_config);
            }
            // No drawable: another window is over this one, it is
            // minimised, or the compositor simply did not produce one in
            // time. Either way there is nothing to render into and nothing
            // to pace against, so the loop is told to back off.
            Acquired::Occluded | Acquired::Timeout => {
                self.no_drawable = true;
            }
            Acquired::Validation => {
                lunalux_log::say!(
                    "viewer-dev: the surface raised a validation error; skipping a redraw"
                );
            }
        };
    }

    /// MV-12: hold the frames the difference tiles read that were shown
    /// this pass, then judge and subtract each difference tile.
    ///
    /// After the streams' own verdicts, because a difference is live only
    /// while both its tiles are.
    fn subtract(&mut self, shown: &[(usize, u32)], gain: u32, psnr: bool, now: Instant) {
        if self.differences.is_empty() {
            return;
        }
        let Self {
            gpu,
            tiles,
            composition,
            blit,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            resends,
            differences,
            difference_pass,
            difference_display,
            ..
        } = self;
        for &(index, rtp) in shown {
            let (Some(place), Some(unpacker)) = (
                composition.place_of_stream(index),
                tiles[index].unpacker.as_ref(),
            ) else {
                continue;
            };
            for difference in differences.iter_mut() {
                if difference.reads(place) {
                    difference.hold(
                        &gpu.device,
                        &gpu.queue,
                        difference_pass,
                        place,
                        unpacker,
                        rtp,
                    );
                }
            }
        }
        // Readbacks (strips, squared errors) come back on a poll; this one
        // never waits.
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        let live = |place: usize| {
            composition
                .stream_in_place(place)
                .and_then(|stream| tiles.get(stream))
                .is_some_and(|tile| tile.live)
        };
        difference_display.clear();
        for (k, difference) in differences.iter_mut().enumerate() {
            let (a, b) = difference.sources();
            let shown = difference.update(
                &gpu.device,
                &gpu.queue,
                difference_pass,
                live(a),
                live(b),
                gain,
                psnr,
                now,
            );
            if let Some(line) = difference.report(&shown, now) {
                let label = composition
                    .layout()
                    .tiles()
                    .get(difference.tile)
                    .map_or("", |tile| tile.label());
                lunalux_log::say!("lunalux-view: difference tile {label}: {line}");
            }
            if std::mem::take(&mut difference.resized) {
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                for resend in resends.iter_mut() {
                    resend.invalidate(tiles.len() + k);
                }
            }
            if difference.bind_group.is_none() {
                difference.bind_group = difference
                    .unpacker
                    .as_ref()
                    .map(|unpacker| blit.bind_group(&gpu.device, unpacker.texture_view()));
            }
            difference_display.push(shown);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = tiles.len();
    }

    /// How long a pass should take at `stride` (MV-20), or `None` to draw
    /// at every vsync as ever.
    ///
    /// `stride` of the fastest tile's frame period — so the window draws
    /// as often as a kept frame arrives — but never slower than
    /// [`SLOWEST_WINDOW_PERIOD`], and never slower than an output that
    /// sends faster: an output's own fps wins, and it is composed on a
    /// pass.
    ///
    /// A headless wall (MV-14) always keeps its own time: there is no
    /// vsync to present at, so a pass is due at its outputs' rate — or,
    /// with none on, its fastest tile's.
    fn window_period(&self, stride: u32, sources: &RunningSources) -> Option<Duration> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let outputs: Vec<Option<Duration>> =
            self.resends.iter().map(Resend::frame_period).collect();
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let outputs: Vec<Option<Duration>> = Vec::new();
        let rates = sources.streams().iter().map(|stream| stream.frame_rate());
        if self.surface.is_none() {
            return Some(paced_period(stride, rates, outputs));
        }
        window_period(stride, rates, outputs)
    }

    /// Compose each wall into its re-send's next frame, if there is one.
    ///
    /// The tiles handed over are the ones with a picture, placed by the
    /// **wall's** raster rather than the window's — see `compose`'s module
    /// docs for why those are different — and letterboxed by the same
    /// function `draw_scene` uses, so what leaves the machine is framed
    /// exactly like what is on screen.
    ///
    /// **Once per re-send** (MV-06): each sender owns the frames it is
    /// composed into — the compressed one's are the codec's surfaces, the
    /// uncompressed one's are the readback's — so a wall cannot be handed
    /// to both. The placement work is redone per wall as well, because the
    /// two rasters are independently configured; it is a few dozen
    /// rectangles and the pass itself is the cost that matters.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn compose_wall(&mut self) {
        if self.resends.is_empty() {
            return;
        }
        // Split borrows: the re-sends are composed into while the tiles and
        // the composition they are composed *from* are read.
        let Self {
            gpu,
            tiles: window_tiles,
            composition,
            resends,
            words: words_state,
            timer,
            differences,
            ..
        } = self;

        for resend in resends.iter_mut() {
            let (width, height) = resend.raster();
            let tiles: Vec<TileSource<'_>> = window_tiles
                .iter()
                .enumerate()
                .filter_map(|(index, tile)| {
                    let unpacker = tile.unpacker.as_ref()?;
                    // MV-23: a tile with no signal leaves its area to the
                    // clear, black, with NO SIGNAL burnt in from the words.
                    if !tile.live {
                        return None;
                    }
                    // A stream the composition has no tile for is not on
                    // the wall either — the same legitimate state
                    // `draw_scene` allows, and for the same reason.
                    let cell = composition.cell(index, width, height)?;
                    let (x, y, w, h) = letterbox(unpacker.width(), unpacker.height(), cell);
                    // A cell rounded down to nothing contributes nothing; a
                    // zero-extent dispatch is a validation error.
                    if w < 1.0 || h < 1.0 {
                        return None;
                    }
                    Some(TileSource {
                        stream: index,
                        source: unpacker.source_buffer(),
                        src_width: unpacker.width(),
                        src_height: unpacker.height(),
                        dst: (x as u32, y as u32, w as u32, h as u32),
                    })
                })
                // MV-12: a difference tile goes out like any other, in the
                // compose slots after the streams'.
                .chain(
                    differences
                        .iter()
                        .enumerate()
                        .filter_map(|(k, difference)| {
                            let unpacker = difference.unpacker.as_ref()?;
                            if !difference.live {
                                return None;
                            }
                            let cell = composition.layout().cell(difference.tile, width, height);
                            let (x, y, w, h) = letterbox(unpacker.width(), unpacker.height(), cell);
                            if w < 1.0 || h < 1.0 {
                                return None;
                            }
                            Some(TileSource {
                                stream: window_tiles.len() + k,
                                source: unpacker.source_buffer(),
                                src_width: unpacker.width(),
                                src_height: unpacker.height(),
                                dst: (x as u32, y as u32, w as u32, h as u32),
                            })
                        }),
                )
                .collect();

            // The words: the window laid them out at this raster, with the
            // painter its own UMDs use (MV-09), and they are burnt in after
            // the pictures — when this output carries words at all. MV-19:
            // painted only when they are not the version this wall's
            // texture already holds, and burnt only where they are.
            let mut words = Words::None;
            if resend.labels() {
                let version = words_state
                    .current((width, height))
                    .map(|(version, _)| version);
                if let Some(version) = version {
                    let fresh = resend.words_version() != Some(version);
                    let painted = !fresh
                        || words_state.paint(
                            &gpu.device,
                            &gpu.queue,
                            (width, height),
                            resend.overlay_view(),
                            timer,
                        );
                    if fresh && painted {
                        if let Some((_, blocks)) = words_state.current((width, height)) {
                            resend.set_words(&gpu.queue, version, blocks);
                        }
                    }
                    if painted {
                        words = Words::Version(version);
                    }
                }
            }
            resend.pass_timed(&gpu.device, &gpu.queue, &tiles, words, timer);
        }
        words_state.release();
    }

    /// The other platforms' re-send: there is not one. Platform surfaces
    /// are `IOSurface`s and dma-bufs (ADR 0025, LX-11), and a wall composed
    /// through host memory would be the staging this path exists to avoid.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn compose_wall(&mut self) {}

    /// Draw every stream's picture into its cell, and the overlay on top.
    ///
    /// The whole visible output of this tool, in one place, so the
    /// swapchain and a snapshot cannot drift into showing different things.
    fn draw_scene(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let screen = self.screen();
        let mut pass = encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("viewer blit + overlay"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // The letterbox bars, the gaps between cells, and
                        // the whole window before the first frame arrives.
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes,
                occlusion_query_set: None,
                multiview_mask: None,
            })
            .forget_lifetime();

        let (width, height) = (self.surface_config.width, self.surface_config.height);
        let mut drew = false;
        for (index, tile) in self.tiles.iter().enumerate() {
            // MV-23: only a live tile's picture goes up; the rest are
            // the clear's black, never the last frame.
            let (Some(bind_group), Some(unpacker), true) =
                (tile.bind_group.as_ref(), tile.unpacker.as_ref(), tile.live)
            else {
                continue;
            };
            // A stream the composition has no tile for is not on screen —
            // which is a legitimate state, not an error: a layout may have
            // fewer tiles than the window was handed streams.
            let Some(cell) = self.composition.cell(index, width, height) else {
                continue;
            };
            let (x, y, w, h) = letterbox(unpacker.width(), unpacker.height(), cell);
            // A viewport of zero extent is a validation error, and a
            // window dragged down to nothing produces one.
            if w < 1.0 || h < 1.0 {
                continue;
            }
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
            pass.set_pipeline(&self.blit.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..3, 0..1);
            drew = true;
        }
        // MV-12: each difference tile, by the same rule: only while live.
        for difference in &self.differences {
            let (Some(bind_group), Some(unpacker), true) = (
                difference.bind_group.as_ref(),
                difference.unpacker.as_ref(),
                difference.live,
            ) else {
                continue;
            };
            let cell = self
                .composition
                .layout()
                .cell(difference.tile, width, height);
            let (x, y, w, h) = letterbox(unpacker.width(), unpacker.height(), cell);
            if w < 1.0 || h < 1.0 {
                continue;
            }
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
            pass.set_pipeline(&self.blit.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..3, 0..1);
            drew = true;
        }
        if drew {
            // egui draws in window coordinates, so hand the viewport back
            // before it runs.
            pass.set_viewport(0.0, 0.0, width as f32, height as f32, 0.0, 1.0);
        }

        self.egui_renderer.render(&mut pass, &self.overlay, &screen);
    }

    /// Draw the scene into a texture of its own and write it out as a PNG.
    fn render_snapshot(&mut self, path: &Path) -> Result<(), String> {
        let capture = self.capture_scene();
        crate::snapshot::write_png(&self.gpu.device, &capture, path)
    }

    /// The same picture as [`Self::render_snapshot`], as PNG bytes.
    fn snapshot_png(&mut self) -> Result<Vec<u8>, String> {
        let capture = self.capture_scene();
        crate::snapshot::encode_png(&self.gpu.device, &capture)
    }

    /// Draw the scene into a texture of its own and copy it out, on its
    /// way to a PNG.
    fn capture_scene(&mut self) -> crate::snapshot::Capture {
        let (width, height) = (self.surface_config.width, self.surface_config.height);
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("viewer snapshot target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // Same format as the window, so the snapshot goes through the
            // same pipeline and the same colour handling.
            format: self.surface_config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("viewer snapshot"),
            });
        let egui_jobs = self.prepare_overlay(&mut encoder);
        self.draw_scene(&mut encoder, &view, None);
        let capture = crate::snapshot::record(&self.gpu.device, &mut encoder, &texture);
        self.gpu
            .queue
            .submit(egui_jobs.into_iter().chain([encoder.finish()]));
        capture
    }

    /// Upload the current overlay's geometry for a paint into one target.
    fn prepare_overlay(&mut self, encoder: &mut wgpu::CommandEncoder) -> Vec<wgpu::CommandBuffer> {
        let screen = self.screen();
        self.egui_renderer.update_buffers(
            &self.gpu.device,
            &self.gpu.queue,
            encoder,
            &self.overlay,
            &screen,
        )
    }

    /// Ask one stream's pacer what to show this pass, and unpack it on the
    /// GPU if the answer is a new frame.
    ///
    /// `Repeat` needs no work at all: the tile's unpacked texture still
    /// holds the last frame, so the blit above puts the same picture up
    /// again. That is what a repeat *is*, and doing nothing is the honest
    /// implementation of it.
    ///
    /// Returns the RTP timestamp of the frame put in the tile, when one
    /// was. `differenced` says a difference tile reads this one (MV-12), so
    /// its pgroups are wanted even from GPU planes.
    fn advance_picture(
        &mut self,
        index: usize,
        stream: &RunningSource,
        view: &mut StreamView,
        now: Instant,
        audio: Option<&Arc<crate::audio::AudioMonitor>>,
        differenced: bool,
    ) -> Option<u32> {
        let media_now = stream.timebase().now();
        // A compressed stream whose frames arrive as GPU planes (LX-09):
        // everything below is the packed path's, so it goes its own way.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(frames) = stream.gpu_frames() {
            return self.advance_gpu_picture(
                index,
                stream,
                frames,
                view,
                now,
                media_now,
                audio,
                differenced,
            );
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = differenced;
        let Tick::Show(frame) = view.pacer.tick(stream.frames(), media_now) else {
            return None;
        };
        let rtp = frame.rtp_time;
        view.stats.record_frame(&frame, now);
        // The A/V skew's video half, taken here because this is where a
        // frame is decided on: the measurement pairs the *latest* media of
        // each essence, and a frame the pacer dropped is a frame that was
        // superseded. Nothing else on this thread touches the measurement,
        // and the audio pump owns the other half.
        if let Some(audio) = audio {
            if audio.stream_index() == index {
                audio.note_video(&frame);
            }
        }

        // Split borrows: the tile is written while the device is read.
        let Self {
            gpu,
            tiles,
            blit,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            resends,
            timer,
            ..
        } = self;
        let tile = &mut tiles[index];

        // Geometry can only change when the session is reconfigured, but
        // the first frame is always a change from "nothing allocated yet".
        let needs_bind_group = match tile.unpacker.as_mut() {
            Some(unpacker) => {
                let changed = (unpacker.width(), unpacker.height()) != (frame.width, frame.height);
                if changed {
                    if let Err(e) = unpacker.resize(&gpu.device, frame.width, frame.height) {
                        lunalux_log::say!(
                            "viewer-dev: {}: cannot display {}x{}: {e}",
                            stream.label(),
                            frame.width,
                            frame.height
                        );
                        return None;
                    }
                }
                changed
            }
            None => match Unpacker::new(&gpu.device, frame.width, frame.height) {
                Ok(unpacker) => {
                    tile.unpacker = Some(unpacker);
                    true
                }
                Err(e) => {
                    lunalux_log::say!(
                        "viewer-dev: {}: cannot display {}x{}: {e}",
                        stream.label(),
                        frame.width,
                        frame.height
                    );
                    return None;
                }
            },
        };

        let unpacker = tile.unpacker.as_mut().expect("just created or resized");
        if needs_bind_group {
            tile.bind_group = Some(blit.bind_group(&gpu.device, unpacker.texture_view()));
            // The compose pass binds this tile's *source* buffer, which a
            // resize replaces along with the texture. A stale bind group
            // there would point at a freed buffer.
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            for resend in resends.iter_mut() {
                resend.invalidate(index);
            }
        }
        // Timed in two halves rather than through `Unpacker::run`, because
        // the two halves answer different questions and research 06 item 3
        // asked both: `write_buffer` is the CPU memcpy of a whole frame
        // (~5 MB at 1080p, ~20 MB at 4K), and the rest is the driver work
        // of recording and submitting the unpack pass.
        let started = Instant::now();
        // MV-19: on a Mac, no memcpy on this thread. The GPU copies the
        // frame into the tile's source from the pool buffer it was
        // reassembled into (wrapped once per buffer, `host_frames`), and
        // the frame goes back to its pool when that copy is done. Not read
        // in place: measured on prawnstar, the unpack and the compose read
        // host-wrapped pages at half the speed of the tile's own buffer, so
        // one blit costs less GPU than reading there on every pass.
        #[cfg(target_os = "macos")]
        let received = (raw_in_place() && frame.data.len() == unpacker.frame_bytes())
            .then(|| frame.data.page_span())
            .flatten()
            .filter(|_| (unpacker.frame_bytes() as u64).is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT))
            // SAFETY: the span is the frame's own pool buffer, and the frame
            // is kept below until the GPU's copy of it has finished.
            .and_then(|span| unsafe { tile.host.buffer_for(&gpu.device, span, stream.label()) });
        #[cfg(not(target_os = "macos"))]
        let received: Option<wgpu::Buffer> = None;
        // Frame damage is a display fact, not an error: holes carry the
        // previous frame's pixels and frame-model.md says to show them.
        if received.is_none() {
            if let Err(e) = unpacker.upload(&gpu.queue, &frame.data) {
                lunalux_log::say!("viewer-dev: {}: dropping a frame: {e}", stream.label());
                return None;
            }
        }
        let uploaded = Instant::now();
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("unpack_ycbcr422_10"),
            });
        if let Some(received) = &received {
            encoder.copy_buffer_to_buffer(
                received,
                0,
                unpacker.source_buffer(),
                0,
                unpacker.frame_bytes() as u64,
            );
        }
        unpacker.dispatch_timed(&mut encoder, timer.compute(Stage::Tiles));
        gpu.queue.submit([encoder.finish()]);
        let dispatched = Instant::now();
        if received.is_some() {
            gpu.queue.on_submitted_work_done(move || drop(frame));
        }
        view.stats
            .record_upload(uploaded - started, dispatched - uploaded);
        tile.has_picture = true;
        Some(rtp)
    }

    /// [`advance_picture`](Self::advance_picture) for GPU planes (LX-09,
    /// V-06): the same pacing, statistics and A/V note, then one compute
    /// pass from the decoder's planes (dma-bufs, `IOSurface`s) into the
    /// tile's texture — no upload, which is why the upload half of the
    /// recorded cost is zero.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[allow(clippy::too_many_arguments)]
    fn advance_gpu_picture(
        &mut self,
        index: usize,
        stream: &RunningSource,
        frames: &lunalux_stream::FrameReceiver<lunalux_stream::GpuVideoFrame>,
        view: &mut StreamView,
        now: Instant,
        media_now: lunalux_timebase::MediaTime,
        audio: Option<&Arc<crate::audio::AudioMonitor>>,
        differenced: bool,
    ) -> Option<u32> {
        let Tick::Show(frame) = view.gpu_pacer.tick(frames, media_now) else {
            return None;
        };
        let rtp = frame.rtp_time;
        view.stats.record_frame(&frame, now);
        if let Some(audio) = audio {
            if audio.stream_index() == index {
                audio.note_video(&frame);
            }
        }

        let Self {
            gpu,
            tiles,
            blit,
            planar,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            resends,
            timer,
            ..
        } = self;
        // A wall that re-sends composes from each tile's pgroups, which a
        // tile fed GPU planes only has if they are packed for it (V-06).
        // MV-12: and a difference tile subtracts pgroups too.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let pack = !resends.is_empty() || differenced;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let pack = differenced;
        let tile = &mut tiles[index];
        let reallocated = match tile.unpacker.as_mut() {
            Some(unpacker)
                if (unpacker.width(), unpacker.height()) == (frame.width, frame.height) =>
            {
                false
            }
            Some(unpacker) => {
                if let Err(e) = unpacker.resize(&gpu.device, frame.width, frame.height) {
                    lunalux_log::say!(
                        "viewer-dev: {}: cannot display {}x{}: {e}",
                        stream.label(),
                        frame.width,
                        frame.height
                    );
                    return None;
                }
                true
            }
            None => match Unpacker::new(&gpu.device, frame.width, frame.height) {
                Ok(unpacker) => {
                    tile.unpacker = Some(unpacker);
                    true
                }
                Err(e) => {
                    lunalux_log::say!(
                        "viewer-dev: {}: cannot display {}x{}: {e}",
                        stream.label(),
                        frame.width,
                        frame.height
                    );
                    return None;
                }
            },
        };
        let unpacker = tile.unpacker.as_ref().expect("just created or resized");
        if reallocated {
            tile.bind_group = Some(blit.bind_group(&gpu.device, unpacker.texture_view()));
            tile.planes.invalidate();
            // The compose pass's bind group names the source buffer a
            // resize replaced, as in `advance_picture`.
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            for resend in resends.iter_mut() {
                resend.invalidate(index);
            }
        }

        let started = Instant::now();
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("unpack_planar"),
            });
        if let Err(e) = tile.planes.record(
            gpu,
            planar,
            &mut encoder,
            unpacker,
            &frame,
            stream.label(),
            pack,
            timer,
        ) {
            lunalux_log::say!("viewer-dev: {}: dropping a frame: {e}", stream.label());
            return None;
        }
        gpu.queue.submit([encoder.finish()]);
        // The planes go back to the decoder when the frame drops, so it is
        // held until the pass that reads them has finished — not merely
        // been submitted.
        gpu.queue.on_submitted_work_done(move || drop(frame));
        view.stats
            .record_upload(std::time::Duration::ZERO, started.elapsed());
        tile.has_picture = true;
        Some(rtp)
    }
}

/// Whether two layouts of the words would paint the same pixels: the same
/// meshes under the same clips. A callback cannot be compared, so a layout
/// holding one is always new.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn same_words(a: &[egui::ClippedPrimitive], b: &[egui::ClippedPrimitive]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.clip_rect == b.clip_rect
                && match (&a.primitive, &b.primitive) {
                    (egui::epaint::Primitive::Mesh(a), egui::epaint::Primitive::Mesh(b)) => a == b,
                    _ => false,
                }
        })
}

/// The 8x8 blocks of `raster` that a layout of the words paints into,
/// `x | y << 16` (MV-19): every triangle's bounds, clipped, a pixel wider
/// for anti-aliasing. A callback's whole clip counts.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn words_blocks_of(
    primitives: &[egui::ClippedPrimitive],
    raster: (u32, u32),
) -> Vec<u32> {
    use crate::compose::{words_blocks, WORDS_BLOCK};
    let (blocks_x, blocks_y) = words_blocks(raster.0, raster.1);
    let mut marked = vec![false; (blocks_x * blocks_y) as usize];
    let full = egui::Rect::from_min_size(
        egui::Pos2::ZERO,
        egui::vec2(raster.0 as f32, raster.1 as f32),
    );
    let mut mark = |rect: egui::Rect| {
        let rect = rect.expand(1.0).intersect(full);
        if !rect.is_positive() {
            return;
        }
        let block = WORDS_BLOCK as f32;
        let x0 = (rect.min.x / block).floor() as u32;
        let y0 = (rect.min.y / block).floor() as u32;
        let x1 = ((rect.max.x / block).ceil() as u32).min(blocks_x);
        let y1 = ((rect.max.y / block).ceil() as u32).min(blocks_y);
        for y in y0..y1 {
            for x in x0..x1 {
                marked[(y * blocks_x + x) as usize] = true;
            }
        }
    };
    for clipped in primitives {
        match &clipped.primitive {
            egui::epaint::Primitive::Mesh(mesh) => {
                for triangle in mesh.indices.chunks_exact(3) {
                    let mut bounds = egui::Rect::NOTHING;
                    for &index in triangle {
                        if let Some(vertex) = mesh.vertices.get(index as usize) {
                            bounds.extend_with(vertex.pos);
                        }
                    }
                    mark(bounds.intersect(clipped.clip_rect));
                }
            }
            egui::epaint::Primitive::Callback(_) => mark(clipped.clip_rect),
        }
    }
    marked
        .iter()
        .enumerate()
        .filter(|(_, &on)| on)
        .map(|(i, _)| {
            let i = i as u32;
            (i % blocks_x) | (i / blocks_x) << 16
        })
        .collect()
}

/// Whether raw frames are copied to their tile by the GPU from where they
/// were received (MV-19) — yes, unless `LUNALUX_RAW_IN_PLACE=off` asks for
/// the render thread's copy, as `LUNALUX_CODED_CONSUMER=packed` does for
/// decoded frames.
#[cfg(target_os = "macos")]
fn raw_in_place() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LUNALUX_RAW_IN_PLACE").map_or(true, |v| v != "off"))
}

/// The window's GPU work may still be copying received frames out of their
/// pools (MV-19), and the sessions free those pools: wait for it before
/// anything is let go of.
impl Drop for WindowState {
    fn drop(&mut self) {
        let _ = self.gpu.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(2)),
        });
    }
}

impl Blit {
    fn new(device: &wgpu::Device, target: wgpu::TextureFormat) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("viewer blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("viewer blit bindings"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("viewer blit layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("viewer blit"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(target.into())],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("viewer blit sampler"),
            // Linear both ways: a 64x36 test picture blown up to a window
            // is the common case here, and nearest-neighbour on it reads as
            // a rendering bug rather than as magnification.
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        Self {
            pipeline,
            layout,
            sampler,
        }
    }

    /// A bind group pointing this blit at one tile's unpacked texture.
    fn bind_group(&self, device: &wgpu::Device, view: &wgpu::TextureView) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("viewer blit bindings"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }
}

/// Silence the unused-import warning when the constant is only used to
/// document intent; the unpack output format is what [`Blit`] samples.
const _: wgpu::TextureFormat = OUTPUT_FORMAT;

#[cfg(test)]
mod tests {
    use super::*;

    /// The guarantee M3-05 paid for: a delta that never reaches the
    /// renderer — because the render thread stopped, or the channel closed
    /// mid-send — must not take the process down when it drops.
    /// V-05's addendum, at the layer it lived in: unrouting a wall's last
    /// tile stops that tile's session *before* the render thread has
    /// swapped to the set without it, so for a moment the only stream the
    /// window is drawing from reads as disconnected. That used to count as
    /// "every source ended" and closed the wall.
    #[test]
    fn a_live_stream_that_was_unrouted_has_not_run_out() {
        let spec = crate::source::SourceSpec::Synthetic {
            width: 64,
            height: 36,
            fps: 30,
            drift_ppm: 0.0,
        };
        let wall = crate::source::start_growable(&[spec], 1, None).expect("a synthetic wall");
        assert!(
            !every_source_ran_out(&wall),
            "a running stream has not run out"
        );

        // The patch the controller's unroute produces: every tile empty.
        let emptied = wall.patch(&[]).expect("unpatching the last tile");
        assert!(
            !wall.streams()[0].frames().is_connected(),
            "the unrouted tile's session is stopped by the patch, which is the moment at issue"
        );
        assert!(
            !every_source_ran_out(&wall),
            "a stopped live tile is NO SIGNAL, not the end of the run"
        );
        assert!(
            !every_source_ran_out(&emptied),
            "a wall with every tile empty is waiting to be routed to"
        );
        emptied.shutdown();
    }

    /// MV-19: the words' blocks come from the painted triangles — a plate
    /// in one corner is the blocks under it and a pixel of anti-aliasing,
    /// nothing else — and an identical layout is the same words.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_words_blocks_are_the_blocks_their_triangles_cover() {
        let mut mesh = egui::epaint::Mesh::default();
        mesh.add_colored_rect(
            egui::Rect::from_min_max(egui::pos2(9.0, 9.0), egui::pos2(15.0, 15.0)),
            egui::Color32::WHITE,
        );
        let primitives = vec![egui::ClippedPrimitive {
            clip_rect: egui::Rect::EVERYTHING,
            primitive: egui::epaint::Primitive::Mesh(mesh),
        }];
        // 9..15 widened by a pixel is 8..16: exactly block (1, 1) of a
        // 64x32 raster, whose blocks are 8 across.
        assert_eq!(
            super::words_blocks_of(&primitives, (64, 32)),
            vec![1 | 1 << 16]
        );
        assert!(super::same_words(&primitives, &primitives.clone()));
        assert!(!super::same_words(&primitives, &[]));
    }

    /// MV-16: a tile follows its own stream through a patch — kept where
    /// the patch kept it, moved where it moved, new where it is new — by
    /// identity, so two tiles showing one source each keep their own.
    /// MV-20: a half-rate window draws at half its fastest tile's rate,
    /// never slower than 30 a second, and never slower than an output.
    #[test]
    fn a_half_rate_window_draws_half_as_often_but_never_slower_than_an_output() {
        use lunalux_sdp::model::Rational;
        let ms = |d: Option<Duration>| d.map(|d| (d.as_secs_f64() * 1000.0 * 10.0).round() / 10.0);
        let sixty = Rational::new(60, 1);
        let ntsc = Rational::new(60000, 1001);
        let thirty = Rational::new(30, 1);
        let none: [Option<Duration>; 0] = [];

        assert_eq!(
            window_period(1, [sixty], none),
            None,
            "full rate draws at vsync"
        );
        assert_eq!(ms(window_period(2, [sixty, thirty], none)), Some(33.3));
        assert_eq!(ms(window_period(2, [ntsc], none)), Some(33.3));
        assert_eq!(
            ms(window_period(2, [thirty], none)),
            Some(33.3),
            "15 fps tiles still get a 30 Hz window"
        );
        assert_eq!(
            ms(window_period(2, [], none)),
            Some(33.3),
            "an empty wall is a 60 Hz one"
        );
        let sixty_out = Some(Duration::from_secs(1) / 60);
        assert_eq!(
            ms(window_period(2, [sixty], [None, sixty_out])),
            Some(16.7),
            "an output set to 60 fps wins"
        );
        let thirty_out = Some(Duration::from_secs(1) / 30);
        assert_eq!(ms(window_period(2, [sixty], [thirty_out])), Some(33.3));
    }

    #[test]
    fn a_tile_follows_its_own_stream_through_a_patch() {
        let (a, b, c) = (Arc::new(1), Arc::new(2), Arc::new(3));
        let twin = Arc::new(1); // equal to `a`, and not `a`
        let old = [Arc::clone(&a), Arc::clone(&b), Arc::clone(&c)];

        // Tile 2 patched to something new; 1 and 3 untouched.
        let fresh = [Arc::clone(&a), Arc::new(9), Arc::clone(&c)];
        assert_eq!(carried(&old, &fresh), [Some(0), None, Some(2)]);
        // Reordered: each follows its stream to its new slot.
        let fresh = [Arc::clone(&c), Arc::clone(&a), Arc::clone(&b)];
        assert_eq!(carried(&old, &fresh), [Some(2), Some(0), Some(1)]);
        // Equal is not the same stream.
        assert_eq!(carried(&old, &[Arc::clone(&twin)]), [None]);
        // One stream is followed by one tile, however often it appears.
        let fresh = [Arc::clone(&a), Arc::clone(&a)];
        assert_eq!(carried(&old, &fresh), [Some(0), None]);
        // Emptied, and filled from empty.
        assert!(carried(&old, &[]).is_empty());
        assert_eq!(carried::<i32>(&[], &[Arc::clone(&a)]), [None]);

        // What follows: the kept entries themselves, and new ones only
        // where nothing was kept.
        let tiles = vec!["tile 1 picture", "tile 2 picture", "tile 3 picture"];
        let from = [Some(0), None, Some(2), None];
        assert_eq!(
            follow(tiles, &from, ["new", "new", "new", "new"]),
            ["tile 1 picture", "new", "tile 3 picture", "new"]
        );
    }

    /// The same, against a real patch of a 2x2 wall: patching tile 2
    /// leaves tiles 1, 3 and 4 to be followed — including tile 4, which
    /// shows the same source as tile 1 and is a session of its own.
    #[test]
    fn patching_tile_2_of_a_2x2_wall_keeps_the_other_three_tiles() {
        let spec = |height| crate::source::SourceSpec::Synthetic {
            width: 64,
            height,
            fps: 30,
            drift_ppm: 0.0,
        };
        let specs = [spec(36), spec(38), spec(40), spec(36)];
        let wall = crate::source::start_growable(&specs, 2, None).expect("a synthetic wall");
        let patched = wall
            .patch(&[spec(36), spec(42), spec(40), spec(36)])
            .expect("patching tile 2");
        assert_eq!(
            carried(wall.streams(), patched.streams()),
            [Some(0), None, Some(2), Some(3)]
        );
        patched.shutdown();
        wall.shutdown();
    }

    #[test]
    fn an_unapplied_texture_delta_can_be_dropped() {
        let mut delta = egui::epaint::textures::TexturesDelta::default();
        delta.free.insert(egui::TextureId::Managed(7));
        drop(Textures(delta));
    }

    /// Messages left in the channel when the render thread stops are
    /// dropped by the channel itself, deltas included.
    #[test]
    fn a_channel_of_unread_overlays_can_be_dropped() {
        let (to_render, messages) = mpsc::channel();
        let mut delta = egui::epaint::textures::TexturesDelta::default();
        delta.free.insert(egui::TextureId::Managed(1));
        to_render
            .send(ToRender::Overlay {
                primitives: Vec::new(),
                pixels_per_point: 2.0,
                textures: Textures(delta),
            })
            .expect("the receiver is alive");
        drop(messages);
        drop(to_render);
    }
}
