//! The window: winit for the event loop and surface, wgpu for the frame
//! path, egui for the overlay.
//!
//! ADR 0004 is explicit that this tool is throwaway-adjacent and that its
//! value is proving the wgpu video path, not its chrome — so this module
//! is short on purpose. The per-frame sequence is the whole of it:
//!
//! ```text
//!   redraw ─▶ DisplayPacer::tick ─▶ Unpacker::upload + dispatch (compute)
//!                 │                            │
//!            (Repeat: show the                  ▼
//!             last frame again)        RGBA8 texture ─▶ blit into the
//!                                                       letterboxed
//!                                                       viewport
//!                                                          │
//!                                              egui overlay on top
//!                                                          ▼
//!                                                     present (vsync)
//! ```
//!
//! Two decisions worth stating:
//!
//! - **The frame to show is chosen by [`DisplayPacer`], not by the
//!   queue.** M3-01's viewer took the newest queued frame every redraw,
//!   which is right about the long run and wrong about every individual
//!   refresh: with two free-running clocks (ADR 0010) and ordinary arrival
//!   jitter, "whatever is queued" judders on a stream that is perfect. The
//!   pacer instead keeps a schedule derived from the session's measured
//!   sender rate and reports its repeats and skips as counts. What the
//!   viewer adds is only the vsync tick and the picture.
//! - **The redraw loop is driven by vsync, not by frame arrival.** With
//!   `PresentMode::Fifo` the present call paces this thread at the
//!   display's refresh rate, and the stream's rate is reported separately.
//!   Making the window redraw on frame arrival instead would hide exactly
//!   the mismatch (stream fps vs display fps) a person opens this tool to
//!   see — and would leave the pacer nothing to pace against.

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
use crate::source::RunningSource;
use crate::unpack::{Unpacker, OUTPUT_FORMAT};
use crate::viewstats::ViewStats;

/// This tool's half of the WGSL story: display plumbing, not shared pixel
/// math (see the comment at the top of the file).
const BLIT_WGSL: &str = include_str!("blit.wgsl");

/// Window size the viewer opens at when the stream's geometry is not known
/// yet. Deliberately not 1920x1080: the picture is letterboxed into
/// whatever the window is, and starting at a size no stream has keeps that
/// path honest from the first redraw.
const INITIAL_SIZE: (u32, u32) = (960, 540);

/// How often to redraw while the compositor is giving us no drawable.
/// Slow enough to cost nothing, often enough that the frame queue keeps
/// being drained — a viewer that stopped listening would make the session
/// count evictions for as long as it stayed hidden.
const HIDDEN_REDRAW_INTERVAL: Duration = Duration::from_millis(100);

/// What a completed run measured: the session's counters and the display
/// pacer's.
#[derive(Debug, Default)]
pub struct RunReport {
    pub session: SessionStatsSnapshot,
    pub pacing: PacingStats,
}

/// Run the viewer until the window closes, or until `duration` elapses if
/// one is given. Returns the session's final counters and the pacer's.
///
/// The deadline exists so a run can be scripted: `--duration 10` makes the
/// viewer a repeatable measurement (open, show, report counters, exit)
/// rather than something a person has to close by hand, which is how the
/// M3 demo gets checked in CI or in a session log.
pub fn run(
    source: RunningSource,
    duration: Option<Duration>,
    snapshot: Option<Snapshot>,
) -> Result<RunReport, String> {
    let event_loop = EventLoop::new().map_err(|e| format!("creating the event loop: {e}"))?;
    // Redraw continuously: `PresentMode::Fifo` is what actually paces us,
    // and `Poll` keeps the loop from waiting for input that never comes.
    event_loop.set_control_flow(ControlFlow::Poll);

    let mut app = Viewer {
        pacer: DisplayPacer::new(source.frame_rate()),
        source: Some(source),
        stats: ViewStats::new(),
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
    Ok(app.final_report.take().unwrap_or_else(|| RunReport {
        session: app
            .source
            .take()
            .map(RunningSource::shutdown)
            .unwrap_or_default(),
        pacing: app.pacer.stats(),
    }))
}

struct Viewer {
    /// `Option` only so it can be moved out and shut down cleanly at the
    /// end; it is `Some` for the whole run.
    source: Option<RunningSource>,
    /// Decides, each refresh, whether a new frame goes up. Owned here
    /// rather than in `WindowState` because it outlives the window: its
    /// counts are part of the run's report.
    pacer: DisplayPacer,
    stats: ViewStats,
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
    /// reflects a session that was stopped before its window's egui/wgpu
    /// state was dropped, never the other way around.
    final_report: Option<RunReport>,
}

/// Everything that exists only once there is a window: `winit` creates
/// windows in `resumed`, not before.
struct WindowState {
    window: Arc<Window>,
    gpu: GpuContext,
    surface: wgpu::Surface<'static>,
    surface_config: wgpu::SurfaceConfiguration,
    /// `None` until the first frame says what geometry to allocate for.
    unpacker: Option<Unpacker>,
    blit: Blit,
    egui_context: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    /// Whether a frame has ever been unpacked, i.e. whether the texture
    /// holds a picture worth blitting.
    has_picture: bool,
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

/// The fullscreen pass that puts the unpacked texture on screen.
struct Blit {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// Rebuilt whenever the unpacker's texture is (re)allocated.
    bind_group: Option<wgpu::BindGroup>,
}

impl Viewer {
    /// Tear down in a defined order and stop the event loop: the session
    /// first, so its receive thread winds down before anything it feeds
    /// goes away, *then* the window's egui/wgpu state. Every path that
    /// ends the loop — the user closing the window or quitting, a
    /// non-looping source running out, a `--duration` deadline, or a
    /// caught redraw panic — calls this rather than `event_loop.exit()`
    /// directly, so teardown order never depends on whatever the active
    /// event loop happens to be doing when the decision to exit is made.
    fn shutdown(&mut self, event_loop: &ActiveEventLoop) {
        let session = self
            .source
            .take()
            .map(RunningSource::shutdown)
            .unwrap_or_default();
        self.final_report = Some(RunReport {
            session,
            pacing: self.pacer.stats(),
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
        let title = self
            .source
            .as_ref()
            .map(|s| format!("LunaLux dev viewer — {}", s.description()))
            .unwrap_or_else(|| "LunaLux dev viewer".to_string());
        match WindowState::new(event_loop, &title) {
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
                if let Some(source) = self.source.as_ref() {
                    // `draw_rect` is an Objective-C → Rust callback, a
                    // `nounwind` FFI boundary: a panic that reaches it
                    // becomes an immediate `abort()` — a crash dialog
                    // rather than a diagnosable failure (M3-05). Catching
                    // here, before the stack unwinds anywhere near that
                    // boundary, turns any future redraw panic into a
                    // logged error and an orderly exit instead.
                    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        state.redraw(
                            source,
                            &mut self.pacer,
                            &mut self.stats,
                            self.show_overlay,
                            self.snapshot.as_mut(),
                        );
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
                // deadline.
                let source_ended = self
                    .source
                    .as_ref()
                    .is_some_and(|s| !s.receiver().frames().is_connected())
                    && self.stats.frames_shown() > 0;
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
    fn new(event_loop: &ActiveEventLoop, title: &str) -> Result<Self, String> {
        let attributes = Window::default_attributes()
            .with_title(title)
            .with_inner_size(winit::dpi::LogicalSize::new(INITIAL_SIZE.0, INITIAL_SIZE.1));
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
            window,
            gpu,
            surface,
            surface_config,
            unpacker: None,
            blit,
            egui_context,
            egui_state,
            egui_renderer,
            has_picture: false,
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

    fn redraw(
        &mut self,
        source: &RunningSource,
        pacer: &mut DisplayPacer,
        stats: &mut ViewStats,
        show_overlay: bool,
        mut snapshot: Option<&mut Snapshot>,
    ) {
        let now = Instant::now();
        stats.record_redraw(now);
        // One snapshot per redraw, shared by the pacer and the overlay:
        // the estimate the display paces against and the estimate the
        // overlay reports must be the same estimate, or the picture and
        // the numbers explaining it drift apart.
        let session = source.stats();
        pacer.update(&session.rate);
        self.advance_picture(source, pacer, stats, now);

        let mut overlay =
            self.run_overlay(source, &session, pacer.stats(), stats, now, show_overlay);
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
        if snapshot.as_mut().is_some_and(|s| s.due(self.has_picture)) {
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

    /// Draw the picture and the overlay into `target`.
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
                        // The letterbox bars, and the whole window before
                        // the first frame arrives.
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
        if let (Some(bind_group), Some(unpacker), true) = (
            self.blit.bind_group.as_ref(),
            self.unpacker.as_ref(),
            self.has_picture,
        ) {
            let (x, y, w, h) = letterbox(unpacker.width(), unpacker.height(), width, height);
            pass.set_viewport(x, y, w, h, 0.0, 1.0);
            pass.set_pipeline(&self.blit.pipeline);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..3, 0..1);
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

    /// Ask the pacer what to show this refresh, and unpack it on the GPU
    /// if the answer is a new frame.
    ///
    /// `Repeat` needs no work at all: the unpacked texture still holds the
    /// last frame, so the blit below puts the same picture up again. That
    /// is what a repeat *is*, and doing nothing is the honest
    /// implementation of it.
    fn advance_picture(
        &mut self,
        source: &RunningSource,
        pacer: &mut DisplayPacer,
        stats: &mut ViewStats,
        now: Instant,
    ) {
        let media_now = source.timebase().now();
        let Tick::Show(frame) = pacer.tick(source.receiver().frames(), media_now) else {
            return;
        };
        stats.record_frame(&frame, now);

        // Geometry can only change when the session is reconfigured, but
        // the first frame is always a change from "nothing allocated yet".
        let needs_bind_group = match self.unpacker.as_mut() {
            Some(unpacker) => {
                let changed = (unpacker.width(), unpacker.height()) != (frame.width, frame.height);
                if changed {
                    if let Err(e) = unpacker.resize(&self.gpu.device, frame.width, frame.height) {
                        eprintln!(
                            "viewer-dev: cannot display {}x{}: {e}",
                            frame.width, frame.height
                        );
                        return;
                    }
                }
                changed
            }
            None => match Unpacker::new(&self.gpu.device, frame.width, frame.height) {
                Ok(unpacker) => {
                    self.unpacker = Some(unpacker);
                    true
                }
                Err(e) => {
                    eprintln!(
                        "viewer-dev: cannot display {}x{}: {e}",
                        frame.width, frame.height
                    );
                    return;
                }
            },
        };

        let unpacker = self.unpacker.as_mut().expect("just created or resized");
        if needs_bind_group {
            self.blit.rebind(&self.gpu.device, unpacker.texture_view());
        }
        // Frame damage is a display fact, not an error: holes carry the
        // previous frame's pixels and frame-model.md says to show them.
        if let Err(e) = unpacker.run(&self.gpu.device, &self.gpu.queue, &frame.data) {
            eprintln!("viewer-dev: dropping a frame: {e}");
            return;
        }
        self.has_picture = true;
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
    #[allow(clippy::too_many_arguments)]
    fn run_overlay(
        &mut self,
        source: &RunningSource,
        session: &SessionStatsSnapshot,
        pacing: PacingStats,
        stats: &ViewStats,
        now: Instant,
        show: bool,
    ) -> Overlay {
        let raw_input = self.egui_state.take_egui_input(&self.window);
        self.egui_context.begin_pass(raw_input);
        if show {
            draw_overlay(&self.egui_context, source, session, pacing, stats, now);
        }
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

/// The overlay itself: geometry, the three rates, what the clocks are
/// doing to each other, this viewer's own drops, the damage indicator, and
/// the session counters that say whether the stream is healthy.
fn draw_overlay(
    ctx: &egui::Context,
    source: &RunningSource,
    session: &SessionStatsSnapshot,
    pacing: PacingStats,
    stats: &ViewStats,
    now: Instant,
) {
    egui::Window::new("stream")
        .title_bar(false)
        .resizable(false)
        .anchor(egui::Align2::LEFT_TOP, [8.0, 8.0])
        .show(ctx, |ui| {
            ui.label(egui::RichText::new(source.description()).strong());
            ui.separator();

            let geometry = stats
                .geometry()
                .map(|(w, h)| format!("{w}x{h}"))
                .unwrap_or_else(|| "waiting for the first frame".into());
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

            ui.separator();
            // A damaged frame's holes hold the *previous* frame's pixels,
            // so it can look perfectly plausible. This indicator is the
            // only thing that says otherwise.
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

            ui.separator();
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

            ui.separator();
            ui.label(
                egui::RichText::new("h hides this  ·  q or esc quits")
                    .small()
                    .weak(),
            );
        });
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

/// The viewport rectangle that shows a `frame_w` x `frame_h` picture inside
/// a `window_w` x `window_h` window without distorting it.
///
/// Pixel aspect ratio is assumed square, which is true of every raster this
/// project targets; anamorphic formats would need the SDP to say so.
fn letterbox(frame_w: u32, frame_h: u32, window_w: u32, window_h: u32) -> (f32, f32, f32, f32) {
    let (fw, fh) = (frame_w.max(1) as f32, frame_h.max(1) as f32);
    let (ww, wh) = (window_w.max(1) as f32, window_h.max(1) as f32);
    let scale = (ww / fw).min(wh / fh);
    let (w, h) = (fw * scale, fh * scale);
    (((ww - w) / 2.0).max(0.0), ((wh - h) / 2.0).max(0.0), w, h)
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
            bind_group: None,
        }
    }

    /// Point the blit at a (new) unpacked texture.
    fn rebind(&mut self, device: &wgpu::Device, view: &wgpu::TextureView) {
        self.bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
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
        }));
    }
}

/// Silence the unused-import warning when the constant is only used to
/// document intent; the unpack output format is what `Blit` samples.
const _: wgpu::TextureFormat = OUTPUT_FORMAT;

#[cfg(test)]
mod tests {
    use super::letterbox;

    #[test]
    fn a_matching_aspect_ratio_fills_the_window() {
        let (x, y, w, h) = letterbox(1920, 1080, 960, 540);
        assert_eq!((x, y, w, h), (0.0, 0.0, 960.0, 540.0));
    }

    #[test]
    fn a_wider_picture_gets_bars_above_and_below() {
        // 16:9 into a square window.
        let (x, y, w, h) = letterbox(1920, 1080, 800, 800);
        assert_eq!((x, w), (0.0, 800.0));
        assert_eq!(h, 450.0);
        assert_eq!(y, 175.0);
    }

    #[test]
    fn a_taller_picture_gets_bars_left_and_right() {
        let (x, y, w, h) = letterbox(1080, 1920, 800, 800);
        assert_eq!((y, h), (0.0, 800.0));
        assert_eq!(w, 450.0);
        assert_eq!(x, 175.0);
    }

    #[test]
    fn the_odd_geometry_case_keeps_its_shape() {
        // 64x36 is 16:9 in miniature; blown up into a 4:3 window it must
        // still be 16:9, not stretched.
        let (_, _, w, h) = letterbox(64, 36, 800, 600);
        assert!((w / h - 64.0 / 36.0).abs() < 1e-6, "{w}x{h}");
        // And a genuinely non-16:9 raster keeps its own ratio.
        let (_, _, w, h) = letterbox(64, 64, 800, 600);
        assert!((w - h).abs() < 1e-6, "{w}x{h}");
    }

    #[test]
    fn a_degenerate_window_does_not_produce_a_nan_viewport() {
        let (x, y, w, h) = letterbox(1920, 1080, 0, 0);
        for value in [x, y, w, h] {
            assert!(value.is_finite(), "{value}");
        }
    }
}
