//! GPU-only consumer for the shared Plico shell; window events and input stay in the host.
use crate::{Error, Renderer, Result};
use peniko::Color;
use plico_renderer::{Scene, TextContext};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle, WindowHandle,
};
use std::sync::Arc;
#[path = "window_gpu.rs"]
mod gpu;
pub use gpu::WindowDeviceFactory;
use gpu::{LossWatch, WindowDevice, WindowGpuPool};
use std::rc::Rc;
#[cfg(target_os = "windows")]
#[path = "windows_composition.rs"]
mod windows_composition;
#[cfg(target_os = "windows")]
use windows_composition::Composition;
#[cfg(target_os = "windows")]
pub use windows_composition::WindowsUnderlay;

#[cfg(all(
    feature = "window",
    not(any(target_os = "linux", target_os = "windows", target_os = "macos"))
))]
use winit::window::Window;
// Partial redraw is the normal policy; retain an explicit full-redraw escape hatch.
fn damage_enabled(value: Option<&str>) -> bool {
    !matches!(value, Some("0" | "false"))
}
fn surface_alpha_mode(
    transparent: bool,
    supported: &[wgpu::CompositeAlphaMode],
) -> Option<wgpu::CompositeAlphaMode> {
    use wgpu::CompositeAlphaMode as Alpha;
    if !transparent {
        return Some(Alpha::Auto);
    }
    [Alpha::PreMultiplied, Alpha::Inherit]
        .into_iter()
        .find(|mode| supported.contains(mode))
}

fn surface_present_mode(wayland: bool, supported: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    use wgpu::PresentMode::{Fifo, Mailbox};
    if wayland && supported.contains(&Mailbox) {
        Mailbox
    } else {
        Fifo
    }
}

// Host maintenance uses a one-shot wake, never an idle polling loop.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
#[derive(Default)]
struct IdleResources {
    deadline: Option<std::time::Instant>,
    #[cfg(any(target_os = "macos", test))]
    last_used: Option<std::time::Instant>,
    #[cfg(any(target_os = "macos", test))]
    occluded: bool,
    #[cfg(any(target_os = "macos", test))]
    trimmed: bool,
}
#[cfg(any(target_os = "macos", target_os = "linux", test))]
impl IdleResources {
    const VISIBLE_DELAY: std::time::Duration = std::time::Duration::from_secs(2);
    const OCCLUDED_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

    fn used(&mut self, now: std::time::Instant) {
        let delay = Self::VISIBLE_DELAY;
        #[cfg(any(target_os = "macos", test))]
        let delay = if self.occluded {
            Self::OCCLUDED_DELAY
        } else {
            delay
        };
        self.deadline = Some(now + delay);
        #[cfg(any(target_os = "macos", test))]
        {
            self.last_used = Some(now);
        }
        // Offscreen captures also use GPU resources. They rearm cleanup but
        // do not restore the native swapchain: fit_surface owns that transition.
    }

    #[cfg(any(target_os = "macos", test))]
    fn set_occluded(&mut self, occluded: bool, now: std::time::Instant) {
        if self.occluded == occluded {
            return;
        }
        self.occluded = occluded;
        if let Some(deadline) = &mut self.deadline {
            if occluded {
                *deadline = (*deadline).min(now + Self::OCCLUDED_DELAY);
            } else if let Some(last_used) = self.last_used {
                *deadline = last_used + Self::VISIBLE_DELAY;
            }
        }
    }
    fn due(&self, now: std::time::Instant) -> bool {
        self.deadline.is_some_and(|deadline| deadline <= now)
    }
    fn trimmed(&mut self) {
        self.deadline = None;
        #[cfg(any(target_os = "macos", test))]
        {
            self.trimmed = true;
        }
    }
}

// Keep a bounded margin during interactive growth. Shrink when excess
// exceeds 25% or 576 px. Avoid a timer-driven allocation after every pause.
fn buffer_dimension(active: u32, previous: u32, limit: u32) -> u32 {
    if active > previous {
        active
            .saturating_add((active / 5).min(448))
            .min(limit)
            .max(active)
    } else if previous - active <= (active / 4).min(576) {
        previous
    } else {
        active
    }
}

/// Native surface ownership and notifications used during presentation.
pub trait SurfaceHost: HasDisplayHandle + HasWindowHandle + Send + Sync {
    fn surface_size(&self) -> dpi::PhysicalSize<u32>;
    fn scale_factor(&self) -> f64;
    fn show(&self);
    fn pre_present_notify(&self);
    /// Live Wayland objects from a host that has already enumerated globals.
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    fn wayland_surface(
        &self,
    ) -> Option<(
        &wayland_client::Connection,
        &wayland_client::globals::GlobalList,
        &wayland_client::protocol::wl_surface::WlSurface,
    )> {
        None
    }
    /// Publish the compositor hint matching the selected presentation alpha path.
    fn set_opaque(&self, _opaque: bool) {}
    /// Opt into oversized swapchain images. The host must crop each commit
    /// to the top-left surface_size() pixels, including after recovery.
    fn supports_buffer_crop(&self) -> bool {
        false
    }
}

#[cfg(all(
    feature = "window",
    not(any(target_os = "linux", target_os = "windows", target_os = "macos"))
))]
impl SurfaceHost for Arc<dyn Window> {
    fn surface_size(&self) -> dpi::PhysicalSize<u32> {
        self.as_ref().surface_size()
    }
    fn scale_factor(&self) -> f64 {
        self.as_ref().scale_factor()
    }
    fn show(&self) {
        self.set_visible(true);
    }
    fn pre_present_notify(&self) {
        self.as_ref().pre_present_notify();
    }
}

struct SharedWindow(Arc<dyn SurfaceHost>);
impl std::fmt::Debug for SharedWindow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SharedWindow")
    }
}
impl HasWindowHandle for SharedWindow {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        self.0.window_handle()
    }
}
impl HasDisplayHandle for SharedWindow {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        self.0.display_handle()
    }
}
#[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
#[path = "window_feedback.rs"]
mod feedback;
#[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
#[path = "window_flights.rs"]
mod flights;
#[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
#[path = "window_vulkan.rs"]
mod vulkan;

/// Run a Linux event loop without exporting devices or queues to widgets.
/// Enables preserved swapchain images on eligible opaque Wayland Vulkan
/// windows. Do not use for external GPU content. Custom factories and
/// recording use the ordinary window path.
#[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
pub fn with_private_gpu_queue<T>(run: impl FnOnce() -> T) -> T {
    WindowGpuPool::with_private_queue(run)
}

/// Window renderer without its own event loop or application state.
pub struct WgpuWindow {
    #[cfg(all(feature = "profiling", feature = "surface"))]
    probe: Option<crate::FrameProbe>,
    #[cfg(all(feature = "profiling", feature = "surface"))]
    timings: crate::SurfaceTimings,
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    swap: Option<vulkan::Swap>,
    renderer: Renderer,
    surface: Arc<wgpu::Surface<'static>>,
    gpu_pool: Rc<WindowGpuPool>,
    device: Rc<WindowDevice>,
    loss_watch: Option<Arc<LossWatch>>,
    transparent: bool,
    #[cfg(target_os = "windows")]
    composition: Option<Composition>,
    #[cfg(not(target_arch = "wasm32"))]
    surface_acquire: Option<crate::surface_acquire::Acquire<wgpu::CurrentSurfaceTexture>>,
    #[cfg(not(target_arch = "wasm32"))]
    surface_wake: Option<plico_renderer::WakeCallback>,
    window: Arc<dyn SurfaceHost>,
    config: wgpu::SurfaceConfiguration,
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    feedback: Option<feedback::Feedback>,
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    flights: flights::Flights,
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    wayland_clock: bool,
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    frame_lead: bool,
    // Last fitted content extent and actual swapchain allocation, respectively.
    configured_size: [u32; 2],
    buffer_extent: [u32; 2],
    damage_enabled: bool,
    present_skipped: bool,
    acquire_pending: bool,
    // One unsubmitted encoder, never a second queue of scenes/drawables.
    pending_frame: Option<wgpu::CommandEncoder>,
    pending_frame_stats: [u64; 3],
    // Encoding is not submission. In particular, a new pending target has no
    // readable retained pixels until its commands have reached the queue.
    retained_size: Option<[u32; 2]>,
    // A direct frame replaces the displayed pixels but not the offscreen target.
    direct_frame: Option<crate::scene::SceneFramePlan>,
    initial_frame_ready: bool,
    #[cfg(target_os = "macos")]
    frame_pass: Option<crate::macos_frame_pass::NativeFramePass>,
    #[cfg(target_os = "macos")]
    transaction: Option<crate::macos_transaction::NativeTransaction>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    idle_resources: IdleResources,
    #[cfg(all(
        any(target_os = "linux", target_os = "windows", target_os = "macos"),
        feature = "system-text"
    ))]
    text_scale: Option<u64>,
}
impl WgpuWindow {
    /// Use a custom device factory for windows opened by this event-loop scope.
    /// The returned device must support the supplied surface.
    pub fn with_device_factory<T>(
        factory: std::rc::Rc<crate::WindowDeviceFactory>,
        run: impl FnOnce() -> T,
    ) -> T {
        WindowGpuPool::with_factory(factory, run)
    }

    #[cfg(all(
        feature = "window",
        not(any(target_os = "linux", target_os = "windows", target_os = "macos"))
    ))]
    pub fn new(window: Arc<dyn Window>, transparent: bool) -> Result<Self> {
        Self::from_host(Arc::new(window), transparent)
    }

    pub fn from_host(window: Arc<dyn SurfaceHost>, transparent: bool) -> Result<Self> {
        Self::from_host_with_clock(window, transparent, false)
    }

    /// Use compositor presentation feedback and bounded flights where supported.
    pub fn from_host_with_clock(
        window: Arc<dyn SurfaceHost>,
        transparent: bool,
        enable_wayland_clock: bool,
    ) -> Result<Self> {
        let pool = WindowGpuPool::current(SharedWindow(window.clone()));
        Self::from_host_in_pool(
            window,
            transparent,
            enable_wayland_clock,
            pool,
        )
    }

    fn from_host_in_pool(
        window: Arc<dyn SurfaceHost>,
        transparent: bool,
        _enable_wayland_clock: bool,
        gpu_pool: Rc<WindowGpuPool>,
    ) -> Result<Self> {
        #[cfg(target_os = "windows")]
        let composition = if transparent {
            Composition::for_window(window.as_ref())?
        } else {
            None
        };
        let surface = {
            let _span =
                tracing::trace_span!(target: "plico::perf::startup", "startup.wgpu_surface")
                    .entered();
            Self::create_window_surface(
                &gpu_pool.instance,
                window.clone(),
                #[cfg(target_os = "windows")]
                composition.as_ref(),
            )?
        };
        let surface = Arc::new(surface);
        let (device, renderer) = gpu_pool.renderer_for(&surface)?;
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        let wayland_clock = _enable_wayland_clock
            && window
                .display_handle()
                .is_ok_and(|handle| matches!(handle.as_raw(), RawDisplayHandle::Wayland(_)));
        let configure =
            tracing::trace_span!(target: "plico::perf::startup", "startup.wgpu_surface_configure")
                .entered();
        let config =
            Self::surface_configuration(&renderer, &surface, window.as_ref(), transparent)?;
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        let swap = (gpu_pool.private && wayland_clock && !transparent)
            .then(|| vulkan::Swap::new(&device, &surface, &config, None))
            .flatten();
        #[cfg(not(all(target_os = "linux", feature = "wayland-presentation")))]
        let managed = true;
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        let managed = swap.is_none();
        window.set_opaque(!transparent);
        if managed {
            renderer.configure_surface(&surface, &config);
        }
        drop(configure);
        #[cfg(target_os = "windows")]
        if let Some(composition) = &composition {
            composition.commit()?;
        }
        tracing::info!(adapter=?renderer.adapter_info(),format=?config.format,present_mode=?config.present_mode,"Plico wgpu window renderer initialized");
        #[cfg(target_os = "macos")]
        let frame_pass = (renderer.adapter_info().backend == wgpu::Backend::Metal)
            .then(crate::macos_frame_pass::NativeFramePass::new)
            .flatten();
        #[cfg(target_os = "macos")]
        let transaction = frame_pass
            .as_ref()
            .and_then(|_| crate::macos_transaction::NativeTransaction::new(&surface));
        Ok(Self {
            #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
            swap,
            #[cfg(all(feature = "profiling", feature = "surface"))]
            probe: None,
            #[cfg(all(feature = "profiling", feature = "surface"))]
            timings: Default::default(),
            renderer,
            surface,
            gpu_pool,
            device,
            loss_watch: None,
            transparent,
            #[cfg(target_os = "windows")]
            composition,
            #[cfg(not(target_arch = "wasm32"))]
            surface_acquire: None,
            #[cfg(not(target_arch = "wasm32"))]
            surface_wake: None,
            #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
            feedback: if wayland_clock {
                feedback::Feedback::new(window.clone())
            } else {
                None
            },
            #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
            flights: Default::default(),
            window,
            #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
            frame_lead: false,
            configured_size: [config.width, config.height],
            buffer_extent: [config.width, config.height],
            config,
            #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
            wayland_clock,
            damage_enabled: damage_enabled(std::env::var("PLICO_WGPU_DAMAGE").ok().as_deref()),
            present_skipped: false,
            acquire_pending: false,
            pending_frame: None,
            pending_frame_stats: [0; 3],
            retained_size: None,
            direct_frame: None,
            initial_frame_ready: false,
            #[cfg(target_os = "macos")]
            frame_pass,
            #[cfg(target_os = "macos")]
            transaction,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            idle_resources: IdleResources::default(),
            #[cfg(all(
                any(target_os = "linux", target_os = "windows", target_os = "macos"),
                feature = "system-text"
            ))]
            text_scale: None,
        })
    }
    fn surface_configuration(
        renderer: &Renderer,
        surface: &wgpu::Surface<'_>,
        window: &dyn SurfaceHost,
        transparent: bool,
    ) -> Result<wgpu::SurfaceConfiguration> {
        let caps = renderer.surface_capabilities(surface);
        let size = window.surface_size();
        let wayland = cfg!(target_os = "linux")
            && window
                .display_handle()
                .is_ok_and(|handle| matches!(handle.as_raw(), RawDisplayHandle::Wayland(_)));
        // A matching Vulkan drawable can receive the retained pixels as a
        // texture copy, without sampling them in a second render pass.
        let copy_present = cfg!(target_os = "linux")
            && renderer.adapter_info().backend == wgpu::Backend::Vulkan
            && caps.usages.contains(wgpu::TextureUsages::COPY_DST)
            && caps.formats.contains(&wgpu::TextureFormat::Rgba8Unorm);
        let format = if copy_present {
            Some(wgpu::TextureFormat::Rgba8Unorm)
        } else {
            caps.formats
                .iter()
                .copied()
                .find(|f| {
                    matches!(
                        f,
                        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                    )
                })
                .or_else(|| caps.formats.first().copied())
        }
        .ok_or_else(|| Error::Surface {
            message: "no compatible surface formats".into(),
        })?;
        let alpha_mode =
            surface_alpha_mode(transparent, &caps.alpha_modes).ok_or_else(|| Error::Surface {
                message: format!(
                    "premultiplied transparent window surface unavailable: backend {:?}, modes {:?}",
                    renderer.adapter_info().backend,
                    caps.alpha_modes,
                ),
            })?;
        Ok(wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | if copy_present {
                    wgpu::TextureUsages::COPY_DST
                } else {
                    wgpu::TextureUsages::empty()
                },
            format,
            color_space: wgpu::SurfaceColorSpace::Srgb,
            width: size.width.max(1),
            height: size.height.max(1),
            // Some Wayland compositor/driver pairs stall on FIFO barriers.
            // Choose once per swapchain, with the same policy on device recovery.
            present_mode: surface_present_mode(wayland, &caps.present_modes),
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        })
    }

    /// Whether wgpu has reported loss of this window's current device.
    pub fn device_lost(&self) -> bool {
        !self.device.is_available()
    }

    /// Rebind the existing surface after a reported device loss. When this
    /// returns true, publish the new GPU context and configure text before
    /// constructing the next frame.
    pub fn recover_device(&mut self) -> Result<bool> {
        if !self.device_lost() {
            return Ok(false);
        }
        let (device, renderer) = self.gpu_pool.renderer_for(&self.surface)?;
        let config = Self::surface_configuration(
            &renderer,
            &self.surface,
            self.window.as_ref(),
            self.transparent,
        )?;

        self.abandon_pending_frame();
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Drop any prefetched drawable before wgpu unconfigures the old device.
            self.surface_acquire = None;
        }
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        {
            self.swap = None;
        }
        renderer.configure_recovered_surface(&self.surface, &config)?;
        #[cfg(target_os = "windows")]
        if let Some(composition) = &self.composition {
            composition.commit()?;
        }

        #[cfg(target_os = "macos")]
        {
            if renderer.adapter_info().backend == wgpu::Backend::Metal {
                if let Some(tx) = &mut self.transaction {
                    tx.replaced();
                } else {
                    self.frame_pass = crate::macos_frame_pass::NativeFramePass::new();
                    self.transaction = self.frame_pass.as_ref().and_then(|_| {
                        crate::macos_transaction::NativeTransaction::new(&self.surface)
                    });
                }
            } else {
                self.frame_pass = None;
                self.transaction = None;
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        {
            self.flights.reset();
        }
        self.renderer = renderer;
        self.device = device;
        self.configured_size = [config.width, config.height];
        self.buffer_extent = self.configured_size;
        self.config = config;
        self.present_skipped = false;
        self.acquire_pending = false;
        self.retained_size = None;
        self.direct_frame = None;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.idle_resources = IdleResources {
                #[cfg(any(target_os = "macos", test))]
                occluded: self.idle_resources.occluded,
                ..Default::default()
            };
        }
        #[cfg(all(
            any(target_os = "linux", target_os = "windows", target_os = "macos"),
            feature = "system-text"
        ))]
        {
            self.text_scale = None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.reset_surface_acquire();
        if let Some(watch) = &self.loss_watch {
            watch.take_signal();
            self.device.watch_loss(watch);
        }
        Ok(true)
    }
    /// Install bounded background acquisition on supported desktop backends. The callback must only
    /// wake the event loop; it must never synchronously wait for the UI thread.
    pub fn set_surface_wake(&mut self, wake: plico_renderer::WakeCallback) {
        let watch = Arc::new(LossWatch::new(wake.clone()));
        self.device.watch_loss(&watch);
        self.loss_watch = Some(watch);
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        if self.wayland_clock {
            self.flights.set_wake(wake.clone());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.abandon_pending_frame();
            self.acquire_pending = false;
            // Startup-only A/B switch; no environment lookup in the frame loop.
            let enabled = match std::env::var("PLICO_WGPU_ASYNC_SURFACE").ok().as_deref() {
                Some("0" | "false") => false,
                Some("1" | "true") => {
                    cfg!(target_os = "macos")
                        || (cfg!(any(target_os = "linux", target_os = "windows"))
                            && matches!(
                                self.adapter_info().backend,
                                wgpu::Backend::Vulkan | wgpu::Backend::Dx12
                            ))
                }
                _ => {
                    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
                    if self.wayland_clock
                        && !self.gpu_pool.private
                        && self.adapter_info().backend == wgpu::Backend::Vulkan
                    {
                        self.surface_wake = Some(wake);
                        return;
                    }
                    cfg!(target_os = "macos")
                }
            };
            if !enabled || self.gpu_pool.private {
                self.surface_acquire = None;
                self.surface_wake = None;
                return;
            }
            self.surface_wake = Some(wake);
            self.reset_surface_acquire();
        }
        #[cfg(target_arch = "wasm32")]
        let _ = wake;
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn reset_surface_acquire(&mut self) {
        self.abandon_pending_frame();
        self.surface_acquire = None;
        if let Some(wake) = self.surface_wake.clone() {
            let surface = self.surface.clone();
            match crate::surface_acquire::Acquire::new(move || surface.get_current_texture(), wake)
            {
                Ok(worker) => self.surface_acquire = Some(worker),
                Err(error) => {
                    tracing::warn!(%error, "surface worker unavailable; using synchronous acquisition")
                }
            }
        }
    }
    fn drain_surface_acquire(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(worker) = &self.surface_acquire {
            worker.drain();
        }
    }
    /// Adapter selected for this window; useful for native-backend diagnostics.
    /// Whether this surface was configured to composite transparent pixels.
    pub fn supports_transparency(&self) -> bool {
        self.config.alpha_mode != wgpu::CompositeAlphaMode::Auto
    }

    pub fn adapter_info(&self) -> &wgpu::AdapterInfo {
        self.renderer.adapter_info()
    }

    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    pub fn uses_wayland_clock(&self) -> bool {
        self.wayland_clock
    }
    /// Context shared with framework-owned external GPU surfaces.
    /// Not exported from private presentation pools.
    pub fn gpu_context(&self) -> Option<plico_renderer::source::GpuContext> {
        if self.gpu_pool.private {
            return None;
        }
        let mut context = self.renderer.external_gpu_context();
        context.native_display = self
            .window
            .display_handle()
            .ok()
            .and_then(|handle| native_display(handle.as_raw()));
        Some(plico_renderer::source::GpuContext::new("wgpu", context))
    }
    /// Whether a background acquisition worker is installed. Useful for A/B
    /// diagnostics to distinguish requested configuration from a sync fallback.
    pub fn surface_prefetch_enabled(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.surface_acquire.is_some()
        }
        #[cfg(target_arch = "wasm32")]
        {
            false
        }
    }
    /// Consume a readiness notification, not the acquired texture. The host
    /// requests a redraw only if an earlier frame actually waited for it.
    pub fn take_surface_ready(&self) -> bool {
        let device_ready = self
            .loss_watch
            .as_ref()
            .is_some_and(|watch| watch.take_signal());
        #[cfg(not(target_arch = "wasm32"))]
        let surface_ready = self
            .surface_acquire
            .as_ref()
            .is_some_and(|worker| worker.take_signal());
        #[cfg(target_arch = "wasm32")]
        let surface_ready = false;
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        let device_ready = device_ready | self.flights.take_signal();
        device_ready | surface_ready
    }
    fn cancel_surface_waiter(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(worker) = &self.surface_acquire {
            worker.cancel_waiter();
        }
    }
    /// Reinstall the native measure provider only when device scale/context changes.
    pub fn configure_text(&mut self, text: &mut TextContext) -> Result<()> {
        #[cfg(all(
            any(target_os = "linux", target_os = "windows", target_os = "macos"),
            feature = "system-text"
        ))]
        {
            let scale = self.window.scale_factor();
            if self.text_scale != Some(scale.to_bits())
                || (self.renderer.paragraphs.is_some()
                    && text.raster_backend_name() != plico_text::TextSystem::BACKEND)
            {
                match self.renderer.configure_text(text, scale) {
                    Ok(()) => {}
                    Err(Error::Paragraph { source }) => {
                        tracing::warn!(%source, "native fonts unavailable, using portable text");
                        text.use_portable_paragraphs();
                    }
                    Err(error) => return Err(error),
                }
                self.text_scale = Some(scale.to_bits());
            }
            Ok(())
        }
        #[cfg(not(all(
            any(target_os = "linux", target_os = "windows", target_os = "macos"),
            feature = "system-text"
        )))]
        {
            let _ = text;
            Ok(())
        }
    }
    /// Record a desired extent without restoring idle drawables. Presentation
    /// reconciles it with the live native size and configures the surface once.
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
    }
    fn surface_needs_fit(&self) -> bool {
        #[cfg(not(target_os = "macos"))]
        let restore = false;
        #[cfg(target_os = "macos")]
        let restore = self.idle_resources.trimmed;
        self.configured_size != [self.config.width, self.config.height] || restore
    }
    fn create_window_surface(
        instance: &wgpu::Instance,
        window: Arc<dyn SurfaceHost>,
        #[cfg(target_os = "windows")] composition: Option<&Composition>,
    ) -> Result<wgpu::Surface<'static>> {
        #[cfg(target_os = "windows")]
        if let Some(composition) = composition {
            return composition.create_surface(instance);
        }
        instance
            .create_surface(SharedWindow(window))
            .map_err(|error| Error::Surface {
                message: error.to_string(),
            })
    }

    #[cfg(target_os = "windows")]
    pub fn windows_underlay(&self) -> Option<WindowsUnderlay> {
        self.composition.as_ref().map(Composition::underlay)
    }

    /// Begin one acquire only after the host requests a continuous frame.
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    pub fn prepare_wayland_frame(&self) {
        if self.frame_lead
            && !self.surface_needs_fit()
            && self
                .feedback
                .as_ref()
                .is_some_and(feedback::Feedback::backlogged)
            && let Some(worker) = &self.surface_acquire
        {
            worker.start();
        }
    }

    /// A speculative frame may only start with space on the GPU and a
    /// ready drawable if an asynchronous fetch is in progress.
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    pub fn wayland_frame_ready(&mut self) -> bool {
        if !self.flights.ready(&self.device.device) {
            return false;
        }
        if let Some(worker) = &self.surface_acquire
            && worker.engaged()
        {
            return worker.ready().unwrap_or(false);
        }
        true
    }

    /// Latest compositor presentation and nominal refresh interval (zero for unknown).
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    pub fn wayland_presentation(&mut self) -> Option<(std::time::Instant, std::time::Duration)> {
        self.feedback.as_mut()?.sample()
    }

    /// Keep the pending buffer when the host can render one frame ahead.
    /// Apply on the next draw so that any outstanding acquire is drained first.
    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    pub fn set_wayland_frame_lead(&mut self, enabled: bool) {
        let lead = self.wayland_clock && enabled;
        if lead != self.frame_lead && !self.gpu_pool.private && self.surface_wake.is_some() {
            if lead {
                self.reset_surface_acquire();
            } else {
                self.surface_acquire = None;
            }
        }
        self.frame_lead = lead;
    }

    fn configure_window_surface(&mut self) -> Result<()> {
        self.buffer_extent = [self.config.width, self.config.height];
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        if let Some(old) = self.swap.take() {
            self.swap = vulkan::Swap::new(&self.device, &self.surface, &self.config, Some(&old));
            if self.swap.is_some() {
                return Ok(());
            }
        }
        self.renderer.configure_surface(&self.surface, &self.config);
        #[cfg(target_os = "windows")]
        if let Some(composition) = &self.composition {
            composition.commit()?;
        }
        Ok(())
    }

    fn fit_surface(&mut self) -> Result<bool> {
        let resized = self.surface_needs_fit();
        if resized {
            #[cfg(all(feature = "profiling", feature = "surface"))]
            let started = self.probe.map(|_| std::time::Instant::now());
            self.drain_surface_acquire();
            let active = [self.config.width, self.config.height];
            let crop = self.window.supports_buffer_crop()
                && self.config.usage.contains(wgpu::TextureUsages::COPY_DST)
                && self.renderer.adapter_info().backend == wgpu::Backend::Vulkan;
            let extent = if crop {
                let limit = self.device.device.limits().max_texture_dimension_2d;
                std::array::from_fn(|i| buffer_dimension(active[i], self.buffer_extent[i], limit))
            } else {
                active
            };
            let reallocate = !crop || extent != self.buffer_extent;
            if !crop {
                self.configure_window_surface()?;
            } else if reallocate {
                let mut config = self.config.clone();
                [config.width, config.height] = extent;
                self.renderer.configure_surface(&self.surface, &config);
                self.buffer_extent = extent;
            }
            #[cfg(all(feature = "profiling", feature = "surface"))]
            if let Some(started) = started {
                self.timings.resized =
                    self.configured_size != [self.config.width, self.config.height];
                self.timings.surface_configure_ms =
                    reallocate.then(|| started.elapsed().as_secs_f64() * 1e3);
            }
            self.configured_size = [self.config.width, self.config.height];
            #[cfg(target_os = "macos")]
            {
                self.idle_resources.trimmed = false;
            }
        }
        Ok(resized)
    }
    /// Compile supported paint, submit on the GPU, then present. An unsupported
    /// command returns before acquiring/submitting a partial application frame.
    pub fn present(&mut self, scene: &Scene, background: Color) -> Result<bool> {
        self.present_frame(scene, background, false)
    }
    /// Complete the initial retained GPU frame before making a hidden window
    /// visible, then copy it to the surface. A single bounded GPU wait occurs
    /// here; no CPU pixel readback is used. Retries do not show/focus it twice.
    pub fn present_initial(&mut self, scene: &Scene, background: Color) -> Result<bool> {
        self.present_frame(scene, background, !self.initial_frame_ready)
    }
    fn present_frame(&mut self, scene: &Scene, background: Color, initial: bool) -> Result<bool> {
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        if self.wayland_clock
            && self.device.is_available()
            && !self.flights.ready(&self.device.device)
        {
            self.acquire_pending = self.loss_watch.is_some();
            self.present_skipped = false;
            return Ok(false);
        }
        let result = self
            .device
            .ensure_available()
            .and_then(|()| self.present_frame_inner(scene, background, initial));
        if result.is_err() {
            self.abandon_pending_frame();
            self.cancel_surface_waiter();
            self.cancel_transaction_wait();
        }
        result
    }
    fn present_frame_inner(
        &mut self,
        scene: &Scene,
        background: Color,
        initial: bool,
    ) -> Result<bool> {
        self.present_skipped = false;
        self.acquire_pending = false;
        let size = self.window.surface_size();
        if size.width == 0 || size.height == 0 {
            self.abandon_pending_frame();
            self.cancel_surface_waiter();
            self.cancel_transaction_wait();
            return Ok(false);
        }
        self.resize(size.width, size.height);
        let copy_present = self.config.usage.contains(wgpu::TextureUsages::COPY_DST);
        if !copy_present {
            self.renderer.prepare_present(self.config.format)?;
        }
        if initial {
            self.abandon_pending_frame();
            self.renderer.invalidate_scene_damage();
        }
        let profile_surface =
            tracing::enabled!(target: "plico::perf::surface", tracing::Level::TRACE);
        #[cfg(all(feature = "profiling", feature = "surface"))]
        let profile_surface = profile_surface || self.probe.is_some();
        let prepare_started = profile_surface.then(std::time::Instant::now);
        let prepared = self.renderer.prepare_scene_frame(
            scene,
            [size.width, size.height],
            background.components,
        )?;
        let prepare_scene_ms = prepare_started.map(|start| start.elapsed().as_secs_f64() * 1e3);
        #[cfg(all(feature = "profiling", feature = "surface"))]
        if self.probe.is_some() {
            self.timings.scene_prepare_ms = prepare_scene_ms;
        }
        // Planning the pending encoder advanced history, but its target pixels
        // have not been submitted. Only an identical scene may reuse it.
        if self.pending_frame.is_some()
            && (self.surface_needs_fit()
                || !self.renderer.prepared_frame_unchanged(&prepared, true))
        {
            self.abandon_pending_frame();
        }
        if self.pending_frame.is_none()
            && !initial
            && !self.surface_needs_fit()
            && self
                .renderer
                .skip_unchanged_prepared_frame(&prepared, self.damage_enabled)
        {
            self.present_skipped = true;
            self.cancel_surface_waiter();
            self.cancel_transaction_wait();
            return Ok(true);
        }
        // After Wayland idle trim, only the compositor still has the pixels.
        // A matching configure can skip above, but any change needs a full redraw.
        if self.retained_size.is_none() && self.pending_frame.is_none() {
            self.renderer.invalidate_scene_damage();
        }
        #[cfg(target_os = "macos")]
        if !initial
            && self.transaction.as_mut().is_some_and(|tx| {
                tx.defer(
                    self.window.as_ref(),
                    [size.width, size.height],
                    self.frame_pass.as_ref().and_then(|pass| pass.boundary()),
                )
            })
        {
            self.abandon_pending_frame();
            self.cancel_surface_waiter();
            return Ok(false);
        }
        #[cfg(target_os = "macos")]
        let sync_frame = self
            .transaction
            .as_ref()
            .is_some_and(|tx| tx.sync(initial || self.surface_needs_fit()));
        #[cfg(all(not(target_os = "macos"), not(target_arch = "wasm32")))]
        let sync_frame = false;
        #[cfg(target_os = "macos")]
        if self
            .transaction
            .as_ref()
            .is_some_and(|tx| sync_frame || tx.changes_mode(sync_frame))
        {
            // A prefetched drawable snapshots its old transaction mode. Drain
            // before changing that mode or configuring the layer, outside its lock.
            self.abandon_pending_frame();
            self.drain_surface_acquire();
            if let Some(tx) = self.transaction.as_mut() {
                tx.apply(&self.surface, sync_frame)?;
            }
        }
        // The first interaction after idle has no prefetched drawable. Acquire
        // normally instead of rebuilding the whole scene after a worker wake.
        #[cfg(not(target_arch = "wasm32"))]
        let worker = self.surface_acquire.as_ref();
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        let worker = worker.filter(|w| !self.frame_lead || w.engaged());
        #[cfg(not(target_arch = "wasm32"))]
        if !sync_frame
            && !initial
            && !self.surface_needs_fit()
            && let Some(worker) = worker
        {
            match worker.ready() {
                Ok(true) => {}
                Ok(false) => {
                    if self.pending_frame.is_none() {
                        let mut plan = self
                            .renderer
                            .plan_prepared_frame(prepared, self.damage_enabled);
                        if let Some(previous) = &self.direct_frame {
                            plan.repair_after_direct(previous);
                        }
                        // Failed encoding can allocate upload/cache resources too.
                        #[cfg(any(target_os = "macos", target_os = "linux"))]
                        self.idle_resources.used(std::time::Instant::now());
                        if self.retained_size != Some([size.width, size.height]) {
                            self.retained_size = None;
                            self.direct_frame = None;
                        }
                        self.pending_frame = Some(self.renderer.encode_scene_plan(plan)?);
                        self.pending_frame_stats[0] += 1;
                    }
                    self.acquire_pending = true;
                    return Ok(false);
                }
                Err(error) => {
                    self.surface_acquire = None;
                    return Err(Error::Surface {
                        message: error.to_string(),
                    });
                }
            }
        }
        let plan = if self.pending_frame.is_some() {
            None
        } else {
            Some(
                self.renderer
                    .plan_prepared_frame(prepared, self.damage_enabled),
            )
        };
        if plan.as_ref().is_some_and(|plan| plan.unchanged()) {
            self.present_skipped = true;
            // This request is satisfied without consuming the prefetched
            // texture. A delayed proxy wake must not redraw it again.
            self.cancel_surface_waiter();
            self.cancel_transaction_wait();
            return Ok(true);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let prefetched = match (sync_frame || initial || self.surface_needs_fit(), worker) {
            (false, Some(worker)) => match worker.take() {
                Ok(Some(frame)) => Some(frame),
                Ok(None) => {
                    self.acquire_pending = true;
                    // A pending encoder still owns this history. Without one,
                    // planning alone has not established target pixels.
                    if self.pending_frame.is_none() {
                        self.renderer.invalidate_scene_damage();
                    }
                    return Ok(false);
                }
                Err(error) => {
                    self.renderer.invalidate_scene_damage();
                    // Disable the failed worker; the host's bounded recovery
                    // retry can use the original synchronous acquisition path.
                    self.surface_acquire = None;
                    return Err(Error::Surface {
                        message: error.to_string(),
                    });
                }
            },
            _ => None,
        };
        // As in MyGO Metal's fit(), wait for a real frame to restore/change
        // drawables. Hidden resize/DPI notifications only update desired size.
        if initial {
            self.drain_surface_acquire();
        }
        let reconfigured = self.fit_surface()?;
        // Configuration/encoding can allocate resources even if acquisition or
        // submission later fails. Keep one-shot cleanup armed for that case.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        self.idle_resources.used(std::time::Instant::now());
        // Match MyGO's ready-to-show ordering without acquiring a drawable
        // for a hidden window (wgpu Metal deliberately rejects that). The
        // retained path can encode before acquisition. A direct pass needs
        // the current drawable after fit_surface has applied any resize.
        if self.retained_size != Some([size.width, size.height]) {
            self.retained_size = None;
            self.direct_frame = None;
        }
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        if self.swap.is_some() {
            let plan = plan.expect("private presentation never prefetches");
            let result = self.present_preserved(plan, initial);
            if result.is_err() {
                // An acquired image without a matching present cannot
                // re-enter the rotation. Retire the entire generation.
                self.retire_preserved(None)?;
            }
            return result;
        }
        // Direct draws initialize the entire surface, restoring stationary
        // strips for large partial updates. Recording requires a current
        // offscreen target immediately after every present.
        let direct = copy_present
            && !cfg!(feature = "recording")
            && !initial
            && plan
                .as_ref()
                .is_some_and(|p| p.can_draw_direct(self.direct_frame.as_ref()));
        #[cfg(target_arch = "wasm32")]
        let prefetched = None;
        let mut prefetched = prefetched;
        let mut acquire = || {
            let started = profile_surface.then(std::time::Instant::now);
            let acquired = prefetched
                .take()
                .unwrap_or_else(|| self.surface.get_current_texture());
            (
                acquired,
                started.map(|start| start.elapsed().as_secs_f64() * 1e3),
            )
        };
        let early = direct.then(&mut acquire);
        let started = profile_surface.then(std::time::Instant::now);
        let mut direct_frame = None;
        let encoder = if initial {
            let encoder = self
                .renderer
                .prime_scene_plan(plan.expect("initial frame has a plan"))?;
            self.retained_size = Some([size.width, size.height]);
            self.direct_frame = None;
            self.initial_frame_ready = true;
            self.window.show();
            encoder
        } else if let Some(encoder) = self.pending_frame.take() {
            self.pending_frame_stats[1] += 1;
            encoder
        } else {
            let mut plan = plan.expect("fresh frame has a plan");
            if let Some((
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame),
                _,
            )) = &early
            {
                let view = frame.texture.create_view(&Default::default());
                let encoder = self.renderer.encode_scene_target(
                    &plan,
                    Some(crate::renderer::Drawable {
                        view: &view,
                        updates: None,
                        preserved: false,
                    }),
                )?;
                direct_frame = Some(plan);
                encoder
            } else {
                // The first partial update after direct presentation must
                // regenerate the stale offscreen pixels before using Load.
                if let Some(previous) = &self.direct_frame {
                    plan.repair_after_direct(previous);
                }
                self.renderer.encode_scene_plan(plan)?
            }
        };
        let encode_scene_ms = started.map(|s| s.elapsed().as_secs_f64() * 1e3);
        let (acquired, acquire_ms) = early.unwrap_or_else(acquire);
        #[cfg(all(feature = "profiling", feature = "surface"))]
        if self.probe.is_some() {
            self.timings.acquire_ms = acquire_ms;
        }
        let frame = match acquired {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.renderer.abandon_scene_frame(encoder);
                self.configure_window_surface()?;
                #[cfg(target_os = "macos")]
                if let Some(tx) = &mut self.transaction {
                    tx.reconfigured();
                }
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                self.renderer.abandon_scene_frame(encoder);
                self.drain_surface_acquire();
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.surface_acquire = None;
                }
                self.surface = Arc::new(Self::create_window_surface(
                    &self.gpu_pool.instance,
                    self.window.clone(),
                    #[cfg(target_os = "windows")]
                    self.composition.as_ref(),
                )?);
                self.configure_window_surface()?;
                #[cfg(target_os = "macos")]
                if let Some(tx) = &mut self.transaction {
                    tx.replaced();
                }
                #[cfg(not(target_arch = "wasm32"))]
                self.reset_surface_acquire();
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                self.renderer.abandon_scene_frame(encoder);
                return Ok(false);
            }
            other => {
                self.renderer.abandon_scene_frame(encoder);
                return Err(Error::Surface {
                    message: format!("acquire failed: {other:?}"),
                });
            }
        };
        if direct_frame.is_some() {
            self.renderer
                .submit_present_commands(encoder, std::time::Instant::now())?;
        } else if copy_present {
            self.renderer.submit_present_copy(encoder, &frame.texture)?;
        } else if let Err(error) = self.renderer.submit_to_view(
            encoder,
            &frame.texture.create_view(&Default::default()),
            self.config.format,
        ) {
            self.renderer.invalidate_scene_damage();
            return Err(error);
        }
        self.retained_size = Some([size.width, size.height]);
        self.direct_frame = direct_frame;
        let present_started = profile_surface.then(std::time::Instant::now);
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        if self.wayland_clock {
            self.flights.submitted(&self.device.queue);
            if let Some(feedback) = &mut self.feedback {
                feedback.request(
                    #[cfg(feature = "profiling")]
                    self.probe,
                );
            }
        }
        self.window.pre_present_notify();
        let queue_present_started = profile_surface.then(std::time::Instant::now);
        if initial || reconfigured {
            self.renderer.present(frame);
        } else {
            self.renderer.present_scene(frame);
        }
        if let (Some(start), Some(queue_start)) = (present_started, queue_present_started) {
            let end = std::time::Instant::now();
            #[cfg(all(feature = "profiling", feature = "surface"))]
            if self.probe.is_some() {
                self.timings.queue_present_ms = Some((end - queue_start).as_secs_f64() * 1e3);
            }
            tracing::trace!(
                target: "plico::perf::surface",
                prepare_scene_ms,
                encode_scene_ms,
                acquire_ms,
                pre_present_notify_ms = (queue_start - start).as_secs_f64() * 1e3,
                queue_present_ms = (end - queue_start).as_secs_f64() * 1e3,
                surface_present_ms = (end - start).as_secs_f64() * 1e3,
                "wgpu surface timing"
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(tx) = &mut self.transaction {
            tx.presented(
                [size.width, size.height],
                sync_frame,
                self.frame_pass.as_ref().and_then(|pass| pass.boundary()),
            );
        }
        #[cfg(target_os = "macos")]
        if let Some(pass) = &mut self.frame_pass {
            pass.presented();
        }
        #[cfg(not(target_arch = "wasm32"))]
        // Metal can prefetch a drawable. On Vulkan a discarded image may stay
        // acquired until reconfiguration, so request only on demand via ready().
        if cfg!(target_os = "macos")
            && !sync_frame
            && let Some(worker) = &self.surface_acquire
        {
            worker.start();
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        self.idle_resources.used(std::time::Instant::now());
        Ok(true)
    }
}

fn native_display(handle: RawDisplayHandle) -> Option<crate::NativeDisplay> {
    match handle {
        RawDisplayHandle::Xlib(handle) => handle
            .display
            .map(|display| crate::NativeDisplay::X11(display.as_ptr() as usize)),
        RawDisplayHandle::Wayland(handle) => Some(crate::NativeDisplay::Wayland(
            handle.display.as_ptr() as usize,
        )),
        _ => None,
    }
}

impl WgpuWindow {
    /// Supply the host's display-link epoch and sampled interval. None uses
    /// a deadline fallback, useful for hosts without CADisplayLink integration.
    pub fn set_presentation_clock(
        &mut self,
        tick: Option<crate::PresentationTick>,
        interval: std::time::Duration,
    ) {
        #[cfg(target_os = "macos")]
        if let Some(tx) = &mut self.transaction {
            tx.clock(tick, interval);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (tick, interval);
    }
    /// Waiting for a display boundary, distinct from drawable acquisition.
    pub fn presentation_deferred(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.transaction.as_ref().is_some_and(|tx| tx.deferred())
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
    /// A one-shot fallback deadline; absent when the host supplies display ticks.
    pub fn presentation_deadline(&self) -> Option<std::time::Instant> {
        #[cfg(target_os = "macos")]
        {
            self.transaction.as_ref().and_then(|tx| tx.deadline())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
    /// Synchronized submits, immediate submits and new display deferrals.
    pub fn transaction_stats(&self) -> Option<[u64; 3]> {
        #[cfg(target_os = "macos")]
        {
            self.transaction.as_ref().map(|tx| tx.stats())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
    fn cancel_transaction_wait(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(tx) = &mut self.transaction {
            tx.cancel();
        }
    }
    /// Submitted present calls, completed active run-loop passes, additional
    /// presentations in a pass, and observer callbacks. None off Metal/macOS
    /// or if unavailable. Observer ordering follows MyGO's CA commit boundary.
    /// This is observation only: same-pass frames can contain legitimate input.
    pub fn presentation_pass_stats(&self) -> Option<[u64; 4]> {
        #[cfg(target_os = "macos")]
        {
            self.frame_pass.as_ref().and_then(|pass| pass.snapshot())
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
    /// Encoders built while waiting, reused for presentation, and abandoned.
    /// All zero when background acquisition is disabled. Counts are per window.
    pub fn pending_frame_stats(&self) -> [u64; 3] {
        self.pending_frame_stats
    }
    fn abandon_pending_frame(&mut self) {
        if let Some(encoder) = self.pending_frame.take() {
            self.pending_frame_stats[2] += 1;
            if self.device.is_available() {
                self.renderer.abandon_scene_frame(encoder);
            }
        }
    }
    /// A frame is waiting for background acquisition; its event-loop wake will
    /// retry it. This is distinct from a surface failure or an unchanged frame.
    pub fn surface_acquire_pending(&self) -> bool {
        self.acquire_pending
    }
    pub fn last_present_skipped(&self) -> bool {
        self.present_skipped
    }
    pub fn last_damage_coverage(&self) -> f64 {
        self.renderer
            .scene_damage_coverage([self.config.width, self.config.height])
    }
    /// Begin profiling a single present call.
    #[cfg(all(feature = "profiling", feature = "surface"))]
    pub fn begin_frame_probe(&mut self, probe: crate::FrameProbe) {
        self.probe = Some(probe);
        self.renderer.set_frame_probe(Some((probe.id, probe.gpu)));
        crate::window_profile::take_pipeline_ms();
    }

    /// Finish even after a skipped or failed present.
    #[cfg(all(feature = "profiling", feature = "surface"))]
    pub fn end_frame_probe(&mut self) -> crate::SurfaceTimings {
        self.probe = None;
        self.renderer.set_frame_probe(None);
        let mut sample = std::mem::take(&mut self.timings);
        sample.pipeline_create_ms = crate::window_profile::take_pipeline_ms();
        sample.present_mode = match self.config.present_mode {
            wgpu::PresentMode::Fifo => "fifo",
            wgpu::PresentMode::Mailbox => "mailbox",
            _ => "other",
        };
        sample
    }

    /// CPU and GPU work for the most recently submitted frame.
    pub fn frame_budget(&self) -> plico_renderer::FrameBudgetSample {
        self.renderer.frame_budget()
    }
    /// Next one-shot idle maintenance wake on macOS/Linux.
    pub fn maintenance_deadline(&self) -> Option<std::time::Instant> {
        if self.acquire_pending {
            return None;
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.idle_resources.deadline
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            None
        }
    }
    /// Release idle resources when due without rendering or requesting a frame.
    pub fn maintain(&mut self, now: std::time::Instant) {
        // A static window may have no frame after the compositor's reply.
        // Drain the feedback queue during normal event-loop maintenance.
        #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
        if let Some(feedback) = &mut self.feedback {
            feedback.sample();
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if !self.acquire_pending && self.idle_resources.due(now) {
            if self.device.is_available()
                && self
                    .surface_acquire
                    .as_ref()
                    .is_some_and(|worker| worker.is_fetching())
            {
                // Match MyGO's busy trim retry. An idle prefetch has no waiting
                // frame but draining it here would still block the event loop.
                self.idle_resources.deadline = Some(now + IdleResources::OCCLUDED_DELAY);
                return;
            }
            // Wayland retains the submitted buffer across same-size configures.
            // Idle trim may drop the target and text caches without forgetting
            // which commands the compositor still displays. Explicit trim and
            // invalidation must continue to discard that snapshot.
            #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
            let presented = (self.wayland_clock
                && self.damage_enabled
                && self.device.is_available()
                && self.retained_size.is_some()
                && self.pending_frame.is_none())
            .then(|| std::mem::take(&mut self.renderer.scene_damage));
            self.trim_window_resources(true);
            #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
            if let Some(presented) = presented {
                self.renderer.scene_damage = presented;
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = now;
    }
    /// Update the idle maintenance policy when the compositor covers the window.
    pub fn set_occluded(&mut self, occluded: bool, now: std::time::Instant) {
        #[cfg(target_os = "macos")]
        self.schedule_occlusion_trim(occluded, now);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = now;
            if occluded {
                self.trim_gpu_cache();
            }
        }
    }

    #[cfg(any(
        target_os = "macos",
        all(target_os = "linux", feature = "window", test)
    ))]
    fn schedule_occlusion_trim(&mut self, occluded: bool, now: std::time::Instant) {
        if occluded {
            // A covered window no longer needs a queued frame. Let an in-flight
            // fetch finish on its worker while the maintenance deadline runs.
            self.cancel_transaction_wait();
            self.abandon_pending_frame();
            self.cancel_surface_waiter();
            self.acquire_pending = false;
        }
        self.idle_resources.set_occluded(occluded, now);
    }
    /// Drain acquisition while the native window is still visible, before the
    /// host hides/minimizes it. Retain target pixels for OS window animations.
    pub fn prepare_hide(&mut self) {
        self.cancel_transaction_wait();
        self.abandon_pending_frame();
        self.drain_surface_acquire();
        self.acquire_pending = false;
    }
    /// Release derived caches and the macOS/Linux retained offscreen target.
    /// macOS also shrinks spare drawables; Linux keeps its real surface extent.
    /// The compositor owns the presented last frame. Next present redraws fully.
    pub fn trim_gpu_cache(&mut self) {
        self.trim_window_resources(false);
    }

    fn trim_window_resources(&mut self, visible_idle: bool) {
        if !self.device.is_available() {
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            self.idle_resources.trimmed();
            return;
        }
        self.cancel_transaction_wait();
        self.abandon_pending_frame();
        self.drain_surface_acquire();
        self.acquire_pending = false;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            self.retained_size = None;
            self.direct_frame = None;
        }
        #[cfg(target_os = "macos")]
        if !self.idle_resources.trimmed {
            // MyGO's idle Metal trim: changing drawableSize preserves the last
            // compositor-owned frame while returning spare full-size buffers.
            let mut small = self.config.clone();
            small.width = 1;
            small.height = 1;
            self.renderer.configure_surface(&self.surface, &small);
            self.configured_size = [1, 1];
            self.idle_resources.trimmed();
        }
        #[cfg(target_os = "linux")]
        self.idle_resources.trimmed();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        self.renderer.trim_frame_target();
        if let Err(error) = self.renderer.trim_derived_caches(visible_idle) {
            tracing::debug!(%error, "GPU completion cleanup failed during cache trim");
        }
    }
    pub fn invalidate_presentation(&mut self) {
        self.abandon_pending_frame();
        self.renderer.invalidate_scene_damage();
    }
    /// Enable partial redraw; changing the mode forces a fresh complete frame.
    pub fn set_damage_tracking(&mut self, enabled: bool) {
        if self.damage_enabled != enabled {
            self.invalidate_presentation();
        }
        self.damage_enabled = enabled;
    }

    /// Submit a GPU copy of the last retained frame without repainting or waiting
    /// for pixels. Reuse a completed readback from this window when available.
    #[cfg(all(feature = "recording", not(target_arch = "wasm32")))]
    pub fn copy_retained_frame(
        &self,
        reuse: Option<crate::RetainedFrameReadback>,
    ) -> Option<crate::RetainedFrameReadback> {
        self.retained_size?;
        if !self.device.is_available() {
            return None;
        }
        self.renderer.copy_retained_frame(reuse)
    }

    /// Read premultiplied RGBA8 pixels. Direct frames replay their prepared
    /// snapshot on demand. The last presented extent can differ from a newly
    /// resized native window.
    pub fn read_retained_rgba(&mut self) -> Result<Option<([u32; 2], Vec<u8>)>> {
        self.device.ensure_available()?;
        let Some(size) = self.retained_size else {
            return Ok(None);
        };
        let result = if let Some(plan) = &self.direct_frame {
            let mut snapshot = plan.clone();
            // Replay independently of the target used to seed the surface.
            snapshot.require_full_redraw();
            self.abandon_pending_frame();
            let pixels = snapshot.read_pixels(&mut self.renderer)?;
            self.direct_frame = None;
            Some((size, pixels))
        } else {
            self.renderer.read_retained_rgba()?
        };
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if result.is_some() {
            self.idle_resources.used(std::time::Instant::now());
        }
        Ok(result)
    }
    /// Capture with this window's renderer and paragraph cache, never a different backend.
    pub fn capture_rgba(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        background: Color,
    ) -> Result<Vec<u8>> {
        self.device.ensure_available()?;
        // Capture may replace targets and overwrite shared upload buffers.
        self.abandon_pending_frame();
        let prepared = self.renderer.prepare_scene(scene, size)?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        self.idle_resources.used(std::time::Instant::now());
        self.retained_size = None;
        self.direct_frame = None;
        let result = self
            .renderer
            .render_prepared(&prepared, size, background.components, 0.);
        if result.is_ok() {
            self.retained_size = Some(size);
        }
        result
    }
}

impl Drop for WgpuWindow {
    fn drop(&mut self) {
        self.abandon_pending_frame();
        // Join before renderer/surface/window field destruction. Wake callbacks
        // are event-loop proxies and cannot wait on this dropping host thread.
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.surface_acquire = None;
        }
    }
}

#[cfg(all(test, target_os = "linux", feature = "window"))]
#[path = "window_scroll_damage_tests.rs"]
mod scroll_damage_tests;

#[cfg(all(test, target_os = "linux", feature = "window"))]
#[path = "window_native_tests.rs"]
mod native_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn wayland_prefers_mailbox_when_supported() {
        use wgpu::PresentMode::{Fifo, Immediate, Mailbox};
        assert_eq!(super::surface_present_mode(true, &[Fifo, Mailbox]), Mailbox);
        assert_eq!(super::surface_present_mode(true, &[Fifo, Immediate]), Fifo);
        assert_eq!(super::surface_present_mode(false, &[Fifo, Mailbox]), Fifo);
    }

    #[test]
    fn transparent_surface_requires_premultiplied_or_inherited_alpha() {
        use wgpu::CompositeAlphaMode as Alpha;
        assert_eq!(
            super::surface_alpha_mode(true, &[Alpha::Opaque, Alpha::PostMultiplied]),
            None
        );
        assert_eq!(
            super::surface_alpha_mode(false, &[Alpha::Opaque]),
            Some(Alpha::Auto)
        );
        assert_eq!(
            super::surface_alpha_mode(true, &[Alpha::Inherit, Alpha::PreMultiplied]),
            Some(Alpha::PreMultiplied)
        );
        assert_eq!(
            super::surface_alpha_mode(true, &[Alpha::Inherit]),
            Some(Alpha::Inherit)
        );
    }

    #[test]
    fn idle_resources_arm_once_follow_gpu_work_and_stop_after_trim() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut idle = super::IdleResources::default();
        assert_eq!(idle.deadline, None, "hidden startup needs no trim timer");
        idle.used(now);
        assert!(!idle.due(now + Duration::from_millis(1999)));
        assert!(idle.due(now + Duration::from_secs(2)));
        idle.used(now + Duration::from_secs(1));
        assert!(
            !idle.due(now + Duration::from_secs(2)),
            "drawing postpones idle trim"
        );
        assert!(idle.due(now + Duration::from_secs(3)));
        idle.trimmed();
        assert!(idle.trimmed);
        assert_eq!(idle.deadline, None);
        assert!(
            !idle.due(now + Duration::from_secs(100)),
            "no recurring idle wake"
        );
        idle.used(now + Duration::from_secs(101));
        assert!(
            idle.trimmed,
            "offscreen work must preserve the surface trim state"
        );
        assert_eq!(idle.deadline, Some(now + Duration::from_secs(103)));
    }

    #[test]
    fn occlusion_shortens_idle_timeout_without_extending_it_on_duplicate_events() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut idle = super::IdleResources::default();
        idle.set_occluded(true, now);
        assert_eq!(idle.deadline, None, "occlusion alone creates no GPU work");
        idle.set_occluded(false, now);

        idle.used(now);
        idle.set_occluded(true, now + Duration::from_millis(100));
        idle.set_occluded(true, now + Duration::from_millis(300));
        assert_eq!(idle.deadline, Some(now + Duration::from_millis(600)));
        idle.set_occluded(false, now + Duration::from_millis(400));
        assert_eq!(idle.deadline, Some(now + Duration::from_secs(2)));

        idle.set_occluded(true, now + Duration::from_millis(1800));
        assert_eq!(idle.deadline, Some(now + Duration::from_secs(2)));
        idle.used(now + Duration::from_millis(1900));
        assert_eq!(idle.deadline, Some(now + Duration::from_millis(2400)));
        idle.trimmed();
        idle.set_occluded(false, now + Duration::from_millis(2500));
        assert_eq!(
            idle.deadline, None,
            "visibility does not rearm a completed trim"
        );
    }

    #[test]
    fn cropped_buffers_bound_headroom_and_reuse_across_resizes() {
        use super::buffer_dimension;
        assert_eq!(buffer_dimension(1000, 900, 4096), 1200);
        assert_eq!(buffer_dimension(1100, 1200, 4096), 1200);
        assert_eq!(buffer_dimension(960, 1200, 4096), 1200);
        assert_eq!(buffer_dimension(959, 1200, 4096), 959);
        assert_eq!(buffer_dimension(4000, 1200, 4096), 4096);
        assert_eq!(buffer_dimension(4000, 1200, 8192), 4448);
        assert_eq!(buffer_dimension(4000, 4577, 8192), 4000);
    }

    #[test]
    fn damage_defaults_on_with_an_explicit_full_redraw_override() {
        for value in [None, Some("1"), Some("true"), Some("")] {
            assert!(super::damage_enabled(value));
        }
        for value in [Some("0"), Some("false")] {
            assert!(!super::damage_enabled(value));
        }
    }
}
