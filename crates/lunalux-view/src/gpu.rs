//! Getting a wgpu device — the same way whether or not there is a window.
//!
//! Two callers, one code path: the viewer asks for a device that can
//! present to its surface, and the CPU↔GPU parity test asks for one with no
//! surface at all. The only difference is whether a compatible surface is
//! passed to adapter selection, so both live here and neither can drift
//! into a different device configuration than the other is validated on.

use std::fmt;

use thiserror::Error;

/// Why a GPU could not be obtained.
///
/// [`GpuError::NoAdapter`] is the one every caller has to handle
/// deliberately rather than by unwrapping: it is the normal state of a
/// headless CI runner, where the parity test must skip loudly rather than
/// fail (M3-01 acceptance), and a hard error for the viewer, where a window
/// with no GPU behind it is nothing.
#[derive(Debug, Error)]
pub enum GpuError {
    #[error(
        "no wgpu adapter available on this machine ({backends}): no GPU, no driver, or a \
         headless environment without a software fallback"
    )]
    NoAdapter { backends: String },
    #[error("the GPU adapter refused a device: {0}")]
    NoDevice(String),
    #[error("creating a surface for the window failed: {0}")]
    Surface(String),
}

/// An adapter, a device and its queue: everything GPU work needs.
pub struct GpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

impl fmt::Debug for GpuContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let info = self.adapter.get_info();
        f.debug_struct("GpuContext")
            .field("adapter", &info.name)
            .field("backend", &info.backend.to_string())
            .field("device_type", &format_args!("{:?}", info.device_type))
            .finish()
    }
}

impl GpuContext {
    /// A device with no surface: what the parity test and any offline
    /// conversion wants.
    pub fn headless() -> Result<Self, GpuError> {
        // Under the process's GPU start-up lock, as a window's is (LX-12).
        let _gpu_start_up = lunalux_codec_host::gpu_start_up();
        let instance = wgpu::Instance::new(instance_descriptor());
        Self::from_instance(instance, None)
    }

    /// A device chosen for its ability to present to `surface`.
    ///
    /// Passing the surface to adapter selection matters on machines with
    /// more than one GPU: picking an adapter first and discovering it
    /// cannot drive the window second is a failure mode with no good
    /// recovery.
    pub fn for_surface(
        instance: wgpu::Instance,
        surface: &wgpu::Surface<'_>,
    ) -> Result<Self, GpuError> {
        Self::from_instance(instance, Some(surface))
    }

    fn from_instance(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, GpuError> {
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface,
            apply_limit_buckets: false,
        }))
        .map_err(|_| GpuError::NoAdapter {
            backends: format!("{:?}", wgpu::Instance::enabled_backend_features()),
        })?;

        // Default limits on purpose: everything the *display* path does (a
        // compute pass writing an rgba8unorm storage texture, a fullscreen
        // blit) is core WebGPU, so it runs on the weakest adapter wgpu
        // will hand out, and asking for more would only narrow where the
        // shader is provably correct.
        //
        // One optional feature on top, and only when the adapter already
        // has it: `TEXTURE_FORMAT_16BIT_NORM` is what makes an `R16Unorm`
        // storage texture legal, which is how MV-02's compositor writes a
        // 10-bit plane (see `interop`). **Asked for, never required** — a
        // machine without it renders every window exactly as before and
        // only the re-send is unavailable, which it says by name rather
        // than by failing to open a window. Metal has it, so on this
        // project's first target it is always there.
        //
        // LX-09: on Linux, also the dma-buf import a compressed stream's
        // GPU planes arrive through (`planar_view`). Asked for, never
        // required, by the same rule: without it those planes reach the
        // window through host memory instead, which is slower and says so.
        //
        // MV-19: `TIMESTAMP_QUERY` too, by the same rule — what the wall's
        // GPU budget is measured with (`gpu_timing`). Without it the budget
        // says nothing and everything else is unchanged.
        let wanted = wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
            | wgpu::Features::TIMESTAMP_QUERY
            | if cfg!(target_os = "linux") {
                wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD
                    | wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF
            } else {
                wgpu::Features::empty()
            };
        let required_features = adapter.features() & wanted;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("lunalux-viewer-dev"),
            required_features,
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| GpuError::NoDevice(e.to_string()))?;

        // Without this, a wgpu validation error goes to the `log` crate,
        // which this tool installs no subscriber for — so a mis-shaped
        // pipeline shows up as a blank window and no explanation. It cost
        // an afternoon once (M3-01); it costs three lines to prevent.
        device.on_uncaptured_error(std::sync::Arc::new(|error| {
            lunalux_log::say!("wgpu error: {error}");
        }));

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
        })
    }

    /// A one-line description of what the work is actually running on —
    /// worth printing, because "the GPU path works" means little without
    /// knowing which GPU.
    pub fn describe(&self) -> String {
        let info = self.adapter.get_info();
        format!(
            "{} ({:?}, {} backend, driver {})",
            info.name,
            info.device_type,
            info.backend,
            if info.driver.is_empty() {
                "unreported"
            } else {
                &info.driver
            }
        )
    }
}

/// The instance a caller with no window builds: every backend this build
/// enabled, and whatever `WGPU_BACKEND`/`WGPU_POWER_PREF` say, so a
/// developer can pin the parity test to one backend without a rebuild.
pub fn instance_descriptor() -> wgpu::InstanceDescriptor {
    wgpu::InstanceDescriptor::new_without_display_handle_from_env()
}

/// Block until the GPU has finished the work already submitted.
///
/// wgpu's map/readback path needs the queue driven from the host; this is
/// the one place that does it, so a test that forgets to poll cannot hang
/// mysteriously.
pub fn wait_for_gpu(device: &wgpu::Device) {
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: None,
    });
}
