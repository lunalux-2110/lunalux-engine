//! The window: winit for the event loop and surface, wgpu for the frame
//! path, egui for the overlay.
//!
//! ADR 0004 is explicit that this tool is throwaway-adjacent and that its
//! value is proving the wgpu video path, not its chrome — so this module
//! is short on purpose. The per-frame sequence is the whole of it:
//!
//! ```text
//!   redraw ─▶ for each stream:
//!              DisplayPacer::tick ─▶ Unpacker::upload + dispatch (compute)
//!                 │                            │
//!            (Repeat: show the                  ▼
//!             last frame again)        RGBA8 texture ─▶ blit into that
//!                                                       stream's cell of
//!                                                       the grid
//!                                                          │
//!                                              egui overlay on top
//!                                                          ▼
//!                                                     present (vsync)
//! ```
//!
//! Three decisions worth stating:
//!
//! - **The frame to show is chosen by [`DisplayPacer`], not by the
//!   queue.** M3-01's viewer took the newest queued frame every redraw,
//!   which is right about the long run and wrong about every individual
//!   refresh: with two free-running clocks (ADR 0010) and ordinary arrival
//!   jitter, "whatever is queued" judders on a stream that is perfect. The
//!   pacer instead keeps a schedule derived from the session's measured
//!   sender rate and reports its repeats and skips as counts. What the
//!   viewer adds is only the vsync tick and the picture. There is one
//!   pacer per stream, because two senders' clocks are two clocks.
//! - **The redraw loop is driven by vsync, not by frame arrival.** With
//!   `PresentMode::Fifo` the present call paces this thread at the
//!   display's refresh rate, and the stream's rate is reported separately.
//!   Making the window redraw on frame arrival instead would hide exactly
//!   the mismatch (stream fps vs display fps) a person opens this tool to
//!   see — and would leave the pacer nothing to pace against.
//! - **Several streams share one window, as a grid** (M4-14). Not because
//!   a grid is nicer than several windows, but because it keeps the two
//!   sentences above true: one surface means one present per refresh, so
//!   vsync still paces the loop and the pacers still schedule against a
//!   cadence that exists. N windows on one thread would mean N presents
//!   per pass, each blocking, and a display rate nobody could reason
//!   about. Everything per-stream — pacer, counters, unpacker, texture —
//!   is per-tile; everything per-window — device, surface, overlay — is
//!   allocated once however many streams there are.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

use lunalux_stream::{DisplayPacer, PacingStats, SessionStatsSnapshot, Tick};

use crate::gpu::GpuContext;
use crate::snapshot::Snapshot;
use crate::source::{RunningSource, RunningSources};
use crate::unpack::{Unpacker, OUTPUT_FORMAT};
use crate::viewstats::{UploadCost, ViewStats};

/// This tool's half of the WGSL story: display plumbing, not shared pixel
/// math (see the comment at the top of the file).
const BLIT_WGSL: &str = include_str!("blit.wgsl");

/// Size of one grid cell when the window opens. Deliberately not
/// 1920x1080: the picture is letterboxed into whatever its cell is, and
/// starting at a size no stream has keeps that path honest from the first
/// redraw. A one-stream window is one cell, which is the size this viewer
/// has always opened at.
const INITIAL_CELL: (u32, u32) = (960, 540);

/// The largest window the viewer opens on its own, in logical pixels. A
/// four-cell grid at [`INITIAL_CELL`] would be 1920x1080 of window
/// furniture on a laptop screen; the grid is scaled down to fit inside
/// this instead, and the operator can resize to whatever they actually
/// have.
const MAX_INITIAL_WINDOW: (u32, u32) = (1440, 900);

/// How often to redraw while the compositor is giving us no drawable.
/// Slow enough to cost nothing, often enough that the frame queue keeps
/// being drained — a viewer that stopped listening would make the session
/// count evictions for as long as it stayed hidden.
const HIDDEN_REDRAW_INTERVAL: Duration = Duration::from_millis(100);

/// What one stream's completed run measured.
#[derive(Debug, Default)]
pub struct StreamReport {
    /// The short name of the stream these numbers are about.
    pub label: String,
    pub session: SessionStatsSnapshot,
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
}

/// Run the viewer until the window closes, or until `duration` elapses if
/// one is given. Returns each stream's final counters and its pacer's.
///
/// The deadline exists so a run can be scripted: `--duration 10` makes the
/// viewer a repeatable measurement (open, show, report counters, exit)
/// rather than something a person has to close by hand, which is how the
/// M3 demo gets checked in CI or in a session log.
/// Facts about this window's role that the overlay shows but the render
/// path never uses: whose destination this is, and which interface joins
/// happen on. Both optional — a bare `viewer-dev --addr …` has neither.
#[derive(Default, Clone)]
pub struct WindowIdentity {
    pub identity: Option<String>,
    pub iface: Option<String>,
}

pub fn run(
    sources: RunningSources,
    duration: Option<Duration>,
    snapshot: Option<Snapshot>,
    who: WindowIdentity,
) -> Result<RunReport, String> {
    if sources.is_empty() {
        return Err("nothing to show: no stream was started".to_string());
    }
    let event_loop = EventLoop::new().map_err(|e| format!("creating the event loop: {e}"))?;
    // Redraw continuously: `PresentMode::Fifo` is what actually paces us,
    // and `Poll` keeps the loop from waiting for input that never comes.
    event_loop.set_control_flow(ControlFlow::Poll);

    let views = sources
        .streams()
        .iter()
        .map(|stream| StreamView {
            pacer: DisplayPacer::new(stream.frame_rate()),
            stats: ViewStats::new(),
        })
        .collect();
    let mut app = Viewer {
        views,
        who,
        sources: Some(sources),
        window: None,
        show_overlay: true,
        startup_error: None,
        deadline: duration.map(|d| Instant::now() + d),
        snapshot,
        next_redraw: Instant::now(),
        final_report: None,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("the event loop stopped: {e}"))?;

    if let Some(error) = app.startup_error {
        return Err(error);
    }
    // Every path that stops the loop (`Viewer::shutdown`) already built
    // this; the fallback is only for the startup-error exit above, which
    // returns before reaching here, and is otherwise dead but harmless.
    Ok(app.final_report.take().unwrap_or_default())
}

/// The per-stream state that outlives the window: what this display did
/// with one stream's frames, and what it decided to show when.
struct StreamView {
    /// Decides, each refresh, whether a new frame goes up.
    pacer: DisplayPacer,
    stats: ViewStats,
}

struct Viewer {
    /// `Option` only so it can be moved out and shut down cleanly at the
    /// end; it is `Some` for the whole run.
    sources: Option<RunningSources>,
    /// V-01: whose destination this window is, for the no-signal card.
    who: WindowIdentity,
    /// One per stream, parallel to `sources.streams()`. Owned here rather
    /// than in `WindowState` because these counts outlive the window: they
    /// are the run's report.
    views: Vec<StreamView>,
    window: Option<WindowState>,
    show_overlay: bool,
    /// Set when GPU or surface setup failed, so `run` can report it as an
    /// error rather than as a window that silently never appeared.
    startup_error: Option<String>,
    /// When to close on our own, for a scripted run.
    deadline: Option<Instant>,
    /// A pending `--snapshot` request, if one was asked for.
    snapshot: Option<Snapshot>,
    /// When the next redraw is due. Vsync paces a visible window (the
    /// interval is zero, so redraws are requested back to back and the
    /// present call blocks); a hidden one is paced by this.
    next_redraw: Instant,
    /// Set by [`Viewer::shutdown`] once teardown has actually run. `run`
    /// returns this rather than computing it fresh, so the report always
    /// reflects sessions that were stopped before the window's egui/wgpu
    /// state was dropped, never the other way around.
    final_report: Option<RunReport>,
}

/// Everything that exists only once there is a window: `winit` creates
/// windows in `resumed`, not before.
struct WindowState {
    /// V-01: shown on the no-signal card; never touches the render path.
    identity: Option<String>,
    iface: Option<String>,
    window: Arc<Window>,
    gpu: GpuContext,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    /// One per stream, in the same order — the grid, cell by cell.
    tiles: Vec<Tile>,
    blit: Blit,
    egui_context: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    /// Set when the compositor hands out no drawable: the window is
    /// occluded by another, minimised, or the surface timed out. Cleared on
    /// the next successful acquire.
    ///
    /// Worth a flag rather than an early `return` alone. `PresentMode::Fifo`
    /// is what paces a *visible* window — the present call blocks on vsync
    /// — so a redraw that never reaches a present is not paced by anything,
    /// and the loop spins as fast as the CPU allows. Measured before this
    /// existed: half a million redraws in three seconds behind a terminal
    /// window, and an overlay cheerfully reporting 49,318 fps.
    no_drawable: bool,
}

/// One stream's cell of the grid: everything the picture it shows needs,
/// allocated when that stream's first frame says what geometry to allocate
/// for.
struct Tile {
    /// `None` until the first frame says what geometry to allocate for.
    unpacker: Option<Unpacker>,
    /// Rebuilt whenever this tile's texture is (re)allocated.
    bind_group: Option<wgpu::BindGroup>,
    /// Whether a frame has ever been unpacked into this tile, i.e. whether
    /// its texture holds a picture worth blitting.
    has_picture: bool,
}

impl Tile {
    fn new() -> Self {
        Self {
            unpacker: None,
            bind_group: None,
            has_picture: false,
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

impl Viewer {
    /// Tear down in a defined order and stop the event loop: the sessions
    /// first, so the receive thread winds down before anything it feeds
    /// goes away, *then* the window's egui/wgpu state. Every path that
    /// ends the loop — the user closing the window or quitting, a
    /// non-looping source running out, a `--duration` deadline, or a
    /// caught redraw panic — calls this rather than `event_loop.exit()`
    /// directly, so teardown order never depends on whatever the active
    /// event loop happens to be doing when the decision to exit is made.
    fn shutdown(&mut self, event_loop: &ActiveEventLoop) {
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
        let sessions = self
            .sources
            .take()
            .map(RunningSources::shutdown)
            .unwrap_or_default();
        self.final_report = Some(RunReport {
            streams: labels
                .into_iter()
                .zip(sessions)
                .zip(&self.views)
                .map(|((label, session), view)| StreamReport {
                    label,
                    session,
                    pacing: view.pacer.stats(),
                    upload: view.stats.upload(),
                })
                .collect(),
        });
        self.window = None;
        event_loop.exit();
    }
}

impl ApplicationHandler for Viewer {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let (title, streams) = self
            .sources
            .as_ref()
            .map(|s| (format!("LunaLux dev viewer — {}", s.description()), s.len()))
            .unwrap_or_else(|| ("LunaLux dev viewer".to_string(), 1));
        match WindowState::new(event_loop, &title, streams, &self.who) {
            Ok(state) => {
                // Come to the front. A viewer that opens behind the
                // terminal it was launched from is occluded, which on
                // macOS means the compositor hands out no drawable at all
                // and the window stays blank until someone clicks it.
                state.window.focus_window();
                self.window = Some(state);
            }
            Err(error) => {
                self.startup_error = Some(error);
                event_loop.exit();
            }
        }
    }

    /// Where the redraw cadence is actually decided: ask for the next
    /// redraw when it is due, and otherwise tell the event loop how long it
    /// may sleep.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(state) = self.window.as_ref() else {
            return;
        };
        if Instant::now() >= self.next_redraw {
            event_loop.set_control_flow(ControlFlow::Poll);
            state.window.request_redraw();
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_redraw));
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(state) = self.window.as_mut() else {
            return;
        };
        // egui gets first refusal on input. Its `repaint` hint is
        // deliberately ignored: this viewer already redraws continuously,
        // and acting on the hint here means requesting a redraw *from
        // inside the redraw event* — egui asks for a repaint after every
        // event, `RedrawRequested` included — which preempts
        // `ControlFlow::WaitUntil` and turns the loop into a spin. That is
        // what `about_to_wait` is for; there is exactly one thing deciding
        // the cadence, and it is not this.
        let _ = state.egui_state.on_window_event(&state.window, &event);

        match event {
            WindowEvent::CloseRequested => self.shutdown(event_loop),
            WindowEvent::Resized(size) => state.resize(size.width, size.height),
            WindowEvent::KeyboardInput { event, .. } if event.state.is_pressed() => {
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::Escape) => self.shutdown(event_loop),
                    Key::Character("q") => self.shutdown(event_loop),
                    Key::Character("h") => self.show_overlay = !self.show_overlay,
                    Key::Character("s") => {
                        if let Some(snapshot) = self.snapshot.as_mut() {
                            snapshot.retrigger();
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(sources) = self.sources.as_ref() {
                    // `draw_rect` is an Objective-C → Rust callback, a
                    // `nounwind` FFI boundary: a panic that reaches it
                    // becomes an immediate `abort()` — a crash dialog
                    // rather than a diagnosable failure (M3-05). Catching
                    // here, before the stack unwinds anywhere near that
                    // boundary, turns any future redraw panic into a
                    // logged error and an orderly exit instead.
                    let views = &mut self.views;
                    let show_overlay = self.show_overlay;
                    let snapshot = self.snapshot.as_mut();
                    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        state.redraw(sources, views, show_overlay, snapshot);
                    }))
                    .is_err();
                    if panicked {
                        eprintln!("viewer-dev: the redraw pass panicked; shutting down");
                        self.shutdown(event_loop);
                        return;
                    }
                }
                // Two things close the window without the user: a
                // non-looping replay running out, and a `--duration`
                // deadline. With several streams it takes *every* one of
                // them ending to close the window — one capture reaching
                // its end is not a reason to stop showing the others.
                let source_ended =
                    self.sources.as_ref().is_some_and(|sources| {
                        sources
                            .streams()
                            .iter()
                            .all(|stream| !stream.receiver().frames().is_connected())
                    }) && self.views.iter().any(|view| view.stats.frames_shown() > 0);
                let time_up = self.deadline.is_some_and(|at| Instant::now() >= at);
                if source_ended || time_up {
                    self.shutdown(event_loop);
                    return;
                }
                // An occluded window is redrawn slowly rather than not at
                // all: frames still have to be taken off the queue (the
                // session must not stall behind a consumer that stopped
                // listening), but there is no reason to do it at vsync
                // when nothing is visible. The next redraw is *scheduled*
                // rather than requested here — `request_redraw` preempts
                // `ControlFlow::WaitUntil`, so asking for one immediately
                // would spin however long the wait said.
                self.next_redraw = Instant::now()
                    + if state.no_drawable {
                        HIDDEN_REDRAW_INTERVAL
                    } else {
                        Duration::ZERO
                    };
            }
            _ => {}
        }
    }
}

impl WindowState {
    fn new(
        event_loop: &ActiveEventLoop,
        title: &str,
        streams: usize,
        who: &WindowIdentity,
    ) -> Result<Self, String> {
        let (columns, rows) = grid(streams);
        let (window_width, window_height) = initial_window_size(columns, rows);
        let attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(winit::dpi::LogicalSize::new(window_width, window_height));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|e| format!("creating the window: {e}"))?,
        );

        // The instance is built with the event loop's display handle
        // because GLES/Wayland needs it to present; on Metal and Vulkan it
        // is unused but harmless.
        let instance = wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_with_display_handle(Box::new(
                event_loop.owned_display_handle(),
            ))
            .with_env(),
        );
        let surface = instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("creating a surface for the window: {e}"))?;
        let gpu = GpuContext::for_surface(instance, &surface).map_err(|e| e.to_string())?;
        eprintln!("viewer-dev: rendering on {}", gpu.describe());

        let size = window.inner_size();
        let capabilities = surface.get_capabilities(&gpu.adapter);
        let format = choose_surface_format(&capabilities);
        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            // Vsync, as the brief asks: the present call is what paces the
            // redraw loop, and `Fifo` is the one present mode every backend
            // is required to support.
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

        let blit = Blit::new(&gpu.device, format);
        let egui_context = egui::Context::default();
        let egui_state = egui_winit::State::new(
            egui_context.clone(),
            egui_context.viewport_id(),
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer =
            egui_wgpu::Renderer::new(&gpu.device, format, egui_wgpu::RendererOptions::default());

        Ok(Self {
            identity: who.identity.clone(),
            iface: who.iface.clone(),
            window,
            gpu,
            surface,
            surface_config,
            tiles: (0..streams.max(1)).map(|_| Tile::new()).collect(),
            blit,
            egui_context,
            egui_state,
            egui_renderer,
            no_drawable: false,
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            // Minimised: a zero-sized surface is not configurable, and
            // there is nothing to draw anyway.
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface
            .configure(&self.gpu.device, &self.surface_config);
    }

    /// Whether any tile holds a picture — what `--snapshot` waits for.
    fn has_picture(&self) -> bool {
        self.tiles.iter().any(|tile| tile.has_picture)
    }

    fn redraw(
        &mut self,
        sources: &RunningSources,
        views: &mut [StreamView],
        show_overlay: bool,
        mut snapshot: Option<&mut Snapshot>,
    ) {
        let now = Instant::now();
        // One snapshot of each session per redraw, shared by that stream's
        // pacer and the overlay: the estimate the display paces against
        // and the estimate the overlay reports must be the same estimate,
        // or the picture and the numbers explaining it drift apart.
        let sessions: Vec<SessionStatsSnapshot> =
            sources.streams().iter().map(RunningSource::stats).collect();
        for (index, (stream, view)) in sources.streams().iter().zip(views.iter_mut()).enumerate() {
            view.stats.record_redraw(now);
            view.pacer.update(&sessions[index].rate);
            self.advance_picture(index, stream, view, now);
        }

        let mut overlay = self.run_overlay(sources, &sessions, views, now, show_overlay);
        // Upload egui's textures *now*, not when a drawable is acquired.
        // A pass of the overlay hands over its texture changes exactly
        // once — the font atlas arrives with the very first one — so
        // skipping the upload on a redraw that turns out to have nothing
        // to draw into (an occluded window) loses the atlas permanently
        // and every later overlay renders from a texture that was never
        // filled in. This needs no encoder, so there is no reason to make
        // it wait for one.
        self.upload_overlay_textures(&overlay);

        // The snapshot renders the same scene into a texture of its own
        // rather than copying the swapchain. That costs one extra pass on
        // the rare frames it happens, and buys a `--snapshot` that works
        // when the compositor is handing out no drawable at all — a window
        // behind another window, a minimised window, a machine with no
        // display attached. What is written is what the viewer draws,
        // which is the thing worth checking.
        if snapshot.as_mut().is_some_and(|s| s.due(self.has_picture())) {
            let snapshot = snapshot.as_mut().expect("just checked");
            match self.render_snapshot(&overlay, snapshot.path()) {
                Ok(()) => eprintln!("viewer-dev: wrote {}", snapshot.path().display()),
                Err(e) => eprintln!("viewer-dev: {e}"),
            }
            snapshot.mark_taken();
        }

        // No early `return` past this point: every branch below falls
        // through to the texture-delta cleanup that follows the match, so
        // a `TexturesDelta` is applied and released on every redraw
        // outcome — including the ones with nothing to paint into. Egui's
        // own `Drop` panics if any entry survives unconsumed (M3-05: that
        // used to run only after a successful present, which aborted the
        // process — via the `nounwind` `draw_rect` boundary — on any pass
        // that returned early instead).
        use wgpu::CurrentSurfaceTexture as Acquired;
        match self.surface.get_current_texture() {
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
                let egui_jobs = self.prepare_overlay(&mut encoder, &overlay);
                self.draw_scene(&mut encoder, &view, &overlay);

                self.gpu
                    .queue
                    .submit(egui_jobs.into_iter().chain([encoder.finish()]));
                self.window.pre_present_notify();
                self.gpu.queue.present(frame);
            }
            // Lost and outdated surfaces happen on resize and on display
            // changes; reconfiguring and skipping this redraw is the whole
            // recovery.
            Acquired::Lost | Acquired::Outdated => {
                self.surface
                    .configure(&self.gpu.device, &self.surface_config);
            }
            // No drawable: another window is over this one, it is
            // minimised, or the compositor simply did not produce one in
            // time. Either way there is nothing to render into and nothing
            // to pace against, so the redraw loop is told to back off.
            Acquired::Occluded | Acquired::Timeout => {
                self.no_drawable = true;
            }
            Acquired::Validation => {
                eprintln!("viewer-dev: the surface raised a validation error; skipping a redraw");
            }
        };

        // egui's freed textures must be released *after* the paint that
        // may still reference them — which this always is, whether or not
        // a paint actually happened above: nothing painted this pass can
        // reference a delta taken this same pass. Then the delta itself is
        // cleared so it is empty, not just acted on, when it drops below.
        #[allow(clippy::iter_over_hash_type)]
        for id in &overlay.textures.free {
            self.egui_renderer.free_texture(id);
        }
        overlay.textures.clear();
    }

    /// Draw every stream's picture into its cell, and the overlay on top.
    ///
    /// The whole visible output of this tool, in one place, so the
    /// swapchain and a snapshot cannot drift into showing different things.
    fn draw_scene(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        overlay: &Overlay,
    ) {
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
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            })
            .forget_lifetime();

        let (width, height) = (self.surface_config.width, self.surface_config.height);
        let (columns, rows) = grid(self.tiles.len());
        let mut drew = false;
        for (index, tile) in self.tiles.iter().enumerate() {
            let (Some(bind_group), Some(unpacker), true) = (
                tile.bind_group.as_ref(),
                tile.unpacker.as_ref(),
                tile.has_picture,
            ) else {
                continue;
            };
            let cell = cell(index, columns, rows, width, height);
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
        if drew {
            // egui draws in window coordinates, so hand the viewport back
            // before it runs.
            pass.set_viewport(0.0, 0.0, width as f32, height as f32, 0.0, 1.0);
        }

        self.egui_renderer
            .render(&mut pass, &overlay.primitives, &overlay.screen);
    }

    /// Draw the scene into a texture of its own and write it out as a PNG.
    fn render_snapshot(&mut self, overlay: &Overlay, path: &Path) -> Result<(), String> {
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
        let egui_jobs = self.prepare_overlay(&mut encoder, overlay);
        self.draw_scene(&mut encoder, &view, overlay);
        let capture = crate::snapshot::record(&self.gpu.device, &mut encoder, &texture);
        self.gpu
            .queue
            .submit(egui_jobs.into_iter().chain([encoder.finish()]));

        crate::snapshot::write_png(&self.gpu.device, &capture, path)
    }

    /// Ask one stream's pacer what to show this refresh, and unpack it on
    /// the GPU if the answer is a new frame.
    ///
    /// `Repeat` needs no work at all: the tile's unpacked texture still
    /// holds the last frame, so the blit below puts the same picture up
    /// again. That is what a repeat *is*, and doing nothing is the honest
    /// implementation of it.
    fn advance_picture(
        &mut self,
        index: usize,
        stream: &RunningSource,
        view: &mut StreamView,
        now: Instant,
    ) {
        let media_now = stream.timebase().now();
        let Tick::Show(frame) = view.pacer.tick(stream.receiver().frames(), media_now) else {
            return;
        };
        view.stats.record_frame(&frame, now);

        // Split borrows: the tile is written while the device is read.
        let Self {
            gpu, tiles, blit, ..
        } = self;
        let tile = &mut tiles[index];

        // Geometry can only change when the session is reconfigured, but
        // the first frame is always a change from "nothing allocated yet".
        let needs_bind_group = match tile.unpacker.as_mut() {
            Some(unpacker) => {
                let changed = (unpacker.width(), unpacker.height()) != (frame.width, frame.height);
                if changed {
                    if let Err(e) = unpacker.resize(&gpu.device, frame.width, frame.height) {
                        eprintln!(
                            "viewer-dev: {}: cannot display {}x{}: {e}",
                            stream.label(),
                            frame.width,
                            frame.height
                        );
                        return;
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
                    eprintln!(
                        "viewer-dev: {}: cannot display {}x{}: {e}",
                        stream.label(),
                        frame.width,
                        frame.height
                    );
                    return;
                }
            },
        };

        let unpacker = tile.unpacker.as_mut().expect("just created or resized");
        if needs_bind_group {
            tile.bind_group = Some(blit.bind_group(&gpu.device, unpacker.texture_view()));
        }
        // Timed in two halves rather than through `Unpacker::run`, because
        // the two halves answer different questions and research 06 item 3
        // asked both: `write_buffer` is the CPU memcpy of a whole frame
        // (~5 MB at 1080p, ~20 MB at 4K), and the rest is the driver work
        // of recording and submitting the unpack pass.
        let started = Instant::now();
        // Frame damage is a display fact, not an error: holes carry the
        // previous frame's pixels and frame-model.md says to show them.
        if let Err(e) = unpacker.upload(&gpu.queue, &frame.data) {
            eprintln!("viewer-dev: {}: dropping a frame: {e}", stream.label());
            return;
        }
        let uploaded = Instant::now();
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("unpack_ycbcr422_10"),
            });
        unpacker.dispatch(&mut encoder);
        gpu.queue.submit([encoder.finish()]);
        let dispatched = Instant::now();
        view.stats
            .record_upload(uploaded - started, dispatched - uploaded);
        tile.has_picture = true;
    }
}

/// What one pass of the overlay produced.
struct Overlay {
    primitives: Vec<egui::ClippedPrimitive>,
    screen: egui_wgpu::ScreenDescriptor,
    /// Textures egui wants uploaded before this paint, and released after.
    /// The caller (`WindowState::redraw`) is responsible for consuming
    /// both `set` and `free` and then calling `clear()` on every path out
    /// — epaint's `Drop` panics if either is non-empty when this drops.
    textures: egui::epaint::textures::TexturesDelta,
}

impl WindowState {
    fn run_overlay(
        &mut self,
        sources: &RunningSources,
        sessions: &[SessionStatsSnapshot],
        views: &[StreamView],
        now: Instant,
        show: bool,
    ) -> Overlay {
        let raw_input = self.egui_state.take_egui_input(&self.window);
        self.egui_context.begin_pass(raw_input);
        if show {
            draw_overlay(&self.egui_context, sources, sessions, views, now);
        }
        // The no-signal card is state, not statistics: it draws whether or
        // not the overlay is hidden, because a silent black window is the
        // exact thing V-01 exists to remove. (Live streams draw nothing.)
        draw_no_signal(
            &self.egui_context,
            sources,
            sessions,
            views,
            self.identity.as_deref(),
            self.iface.as_deref(),
            now,
        );
        let output = self.egui_context.end_pass();
        self.egui_state
            .handle_platform_output(&self.window, output.platform_output);

        let pixels_per_point = self.egui_context.pixels_per_point();
        Overlay {
            primitives: self
                .egui_context
                .tessellate(output.shapes, pixels_per_point),
            screen: egui_wgpu::ScreenDescriptor {
                size_in_pixels: [self.surface_config.width, self.surface_config.height],
                pixels_per_point,
            },
            textures: output.textures_delta,
        }
    }

    /// Apply the texture changes one overlay pass produced.
    fn upload_overlay_textures(&mut self, overlay: &Overlay) {
        // Iteration order does not matter: each entry is an independent
        // upload to its own texture.
        #[allow(clippy::iter_over_hash_type)]
        for (id, deltas) in &overlay.textures.set {
            for delta in deltas {
                self.egui_renderer
                    .update_texture(&self.gpu.device, &self.gpu.queue, *id, delta);
            }
        }
    }

    /// Upload the overlay's geometry for a paint into one target.
    fn prepare_overlay(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        overlay: &Overlay,
    ) -> Vec<wgpu::CommandBuffer> {
        self.egui_renderer.update_buffers(
            &self.gpu.device,
            &self.gpu.queue,
            encoder,
            &overlay.primitives,
            &overlay.screen,
        )
    }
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
    sessions: &[SessionStatsSnapshot],
    views: &[StreamView],
    now: Instant,
) {
    let detail = sources.len() == 1;
    egui::Window::new("stream")
        .title_bar(false)
        .resizable(false)
        .anchor(egui::Align2::LEFT_TOP, [8.0, 8.0])
        .show(ctx, |ui| {
            for (index, (stream, view)) in sources.streams().iter().zip(views).enumerate() {
                if index > 0 {
                    ui.separator();
                }
                let Some(session) = sessions.get(index) else {
                    continue;
                };
                stream_block(ui, stream, session, view, now, detail);
            }
            ui.separator();
            ui.label(
                egui::RichText::new("h hides this  ·  q or esc quits")
                    .small()
                    .weak(),
            );
        });
}

/// A centered card for every stream with no signal, over whatever is (or
/// is not) on screen. Independent of the stats overlay's visibility.
fn draw_no_signal(
    ctx: &egui::Context,
    sources: &RunningSources,
    sessions: &[SessionStatsSnapshot],
    views: &[StreamView],
    identity: Option<&str>,
    iface: Option<&str>,
    now: Instant,
) {
    use crate::viewstats::SignalState;
    let mut cards: Vec<Vec<String>> = Vec::new();
    for (index, (stream, view)) in sources.streams().iter().zip(views).enumerate() {
        let state = view.stats.signal(now);
        if state == SignalState::Live {
            continue;
        }
        let packets = sessions.get(index).map(|s| s.packets_placed).unwrap_or(0);
        cards.push(no_signal_lines(
            stream.label(),
            stream.description(),
            iface,
            state,
            now.duration_since(view.stats.started()),
            view.stats.last_frame_at().map(|at| now.duration_since(at)),
            packets,
        ));
    }
    if cards.is_empty() {
        return;
    }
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

/// The no-signal card's lines for one stream — pure, so the wording is
/// testable without a GPU (V-01).
fn no_signal_lines(
    label: &str,
    description: &str,
    iface: Option<&str>,
    state: crate::viewstats::SignalState,
    waited: std::time::Duration,
    last_seen: Option<std::time::Duration>,
    packets: u64,
) -> Vec<String> {
    use crate::viewstats::SignalState;
    let mut lines = Vec::new();
    match state {
        SignalState::NeverSeen => {
            lines.push(format!("{label} — no signal yet"));
            lines.push(format!("waiting {}s", waited.as_secs()));
        }
        SignalState::Lost => {
            lines.push(format!("{label} — signal lost"));
            if let Some(ago) = last_seen {
                lines.push(format!("last seen {:.1}s ago", ago.as_secs_f32()));
            }
        }
        SignalState::Live => return lines,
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

/// One stream's lines of the overlay.
fn stream_block(
    ui: &mut egui::Ui,
    source: &RunningSource,
    session: &SessionStatsSnapshot,
    view: &StreamView,
    now: Instant,
    detail: bool,
) {
    let stats = &view.stats;
    let pacing = view.pacer.stats();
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
        "rx         {} packets, {} drops, {} resyncs",
        session.rx.packets,
        session.rx.drops(),
        session.sequence_resyncs
    ));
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
fn grid(count: usize) -> (u32, u32) {
    let count = count.max(1) as u32;
    let columns = (count as f64).sqrt().ceil() as u32;
    let rows = count.div_ceil(columns);
    (columns.max(1), rows.max(1))
}

/// The window size a `columns` x `rows` grid opens at: one
/// [`INITIAL_CELL`] per cell, scaled down to fit [`MAX_INITIAL_WINDOW`]
/// when that would be bigger than a laptop screen.
fn initial_window_size(columns: u32, rows: u32) -> (u32, u32) {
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
fn cell(index: usize, columns: u32, rows: u32, width: u32, height: u32) -> (f32, f32, f32, f32) {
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
fn letterbox(frame_w: u32, frame_h: u32, cell: (f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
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
            eprintln!(
                "viewer-dev: this surface offers only sRGB formats; the picture will be \
                 lighter than the stream's actual values."
            );
            capabilities.formats[0]
        })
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
/// document intent; the unpack output format is what `Blit` samples.
const _: wgpu::TextureFormat = OUTPUT_FORMAT;

#[cfg(test)]
mod tests {
    use super::{cell, grid, initial_window_size, letterbox, MAX_INITIAL_WINDOW};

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

#[cfg(test)]
mod no_signal_tests {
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
        );
        let text = lines.join("\n");
        assert!(text.contains("no signal yet"), "{text}");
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
        );
        let text = lines.join("\n");
        assert!(text.contains("signal lost"), "{text}");
        assert!(text.contains("last seen 4.2s ago"), "{text}");
        assert!(
            text.contains("packets received 15727868"),
            "a live counter distinguishes 'nothing arriving' from 'arriving but undecodable': {text}"
        );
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
        );
        assert!(lines.is_empty());
    }
}
