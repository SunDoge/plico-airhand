//! Preserved images for private Wayland Vulkan windows. Like GDK 4.18.6
//! (gdkvulkancontext.c), disable clipping and repair each image separately.
//! wgpu owns rendering and transitions, but never configures this surface
//! while the native swapchain is live.
use super::{WgpuWindow, WindowDevice};
use crate::{
    Result,
    scene::{SceneFramePlan, image_history::ImageHistory},
};
use ash::{khr::swapchain, vk};
use std::sync::Arc;
use wgpu::hal::api::Vulkan;

// Imported images retain the allocation, including its parent surface.
struct Owner {
    _surface: Arc<wgpu::Surface<'static>>,
    vk: ash::Device,
    loader: swapchain::Device,
    swap: vk::SwapchainKHR,
    signals: Vec<vk::Semaphore>,
    acquires: Vec<vk::Semaphore>,
}
impl Drop for Owner {
    fn drop(&mut self) {
        // SAFETY: all imports have been released. Rendering fences alone
        // do not cover the presentation engine's semaphore waits.
        unsafe {
            let _ = self.vk.device_wait_idle();
            for &signal in self.signals.iter().chain(&self.acquires) {
                self.vk.destroy_semaphore(signal, None);
            }
            self.loader.destroy_swapchain(self.swap, None);
        }
    }
}

// A view belongs to one imported image, not to the frame that acquired it.
// Some images only receive copies before the next resize and need no view.
struct SwapImage {
    view: Option<wgpu::TextureView>,
    texture: wgpu::Texture,
}

pub(super) struct Swap {
    history: ImageHistory,
    incremental_present: bool,
    #[cfg(test)]
    pub(super) capture: Option<(crate::readback::Layout, wgpu::Buffer)>,
    // Acquisition starts before we know the image index. Rotate by frame,
    // independently of the presentation semaphores indexed by image.
    frame: usize,
    consumed: Vec<Option<wgpu::SubmissionIndex>>,
    images: Vec<SwapImage>,
    owner: Arc<Owner>,
    queue: vk::Queue,
    device: wgpu::Device,
}

impl Drop for Swap {
    fn drop(&mut self) {
        // Drain before reusing this native surface with another swapchain.
        self.images.clear();
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

impl Swap {
    #[cfg(all(test, not(feature = "recording")))]
    pub(super) fn cached_views(&self) -> impl Iterator<Item = &wgpu::TextureView> {
        self.images.iter().filter_map(|image| image.view.as_ref())
    }

    pub(super) fn new(
        gpu: &WindowDevice,
        surface: &Arc<wgpu::Surface<'static>>,
        cfg: &wgpu::SurfaceConfiguration,
        old: Option<&Self>,
    ) -> Option<Self> {
        if cfg.format != wgpu::TextureFormat::Rgba8Unorm
            || !cfg.usage.contains(wgpu::TextureUsages::COPY_DST)
        {
            return None;
        }
        let dev = &gpu.device;
        // SAFETY: the pool chose a presentation-capable device from this
        // instance. No wgpu acquisition, configuration or exported queue can
        // coexist with this swapchain. Only the event loop holds WindowDevice.
        unsafe {
            let d = dev.as_hal::<Vulkan>()?;
            let i = d.shared_instance();
            let raw = surface.as_hal::<Vulkan>()?.raw_native_handle()?;
            let loader = swapchain::Device::new(i.raw_instance(), d.raw_device());
            let vk = d.raw_device().clone();
            let khr = ash::khr::surface::Instance::new(i.entry(), i.raw_instance());
            let physical = d.raw_physical_device();
            let caps = khr
                .get_physical_device_surface_capabilities(physical, raw)
                .ok()?;
            let extent = vk::Extent2D {
                width: cfg.width,
                height: cfg.height,
            };
            let usage = vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST;
            #[cfg(test)]
            let usage = usage | vk::ImageUsageFlags::TRANSFER_SRC;
            let format = vk::Format::R8G8B8A8_UNORM;
            let space = vk::ColorSpaceKHR::SRGB_NONLINEAR;
            let present_mode = match cfg.present_mode {
                wgpu::PresentMode::Mailbox => vk::PresentModeKHR::MAILBOX,
                wgpu::PresentMode::Fifo => vk::PresentModeKHR::FIFO,
                _ => return None,
            };
            if !caps.supported_usage_flags.contains(usage)
                || !caps
                    .supported_composite_alpha
                    .contains(vk::CompositeAlphaFlagsKHR::OPAQUE)
                || (caps.current_extent.width != u32::MAX && extent != caps.current_extent)
                || !(caps.min_image_extent.width..=caps.max_image_extent.width).contains(&cfg.width)
                || !(caps.min_image_extent.height..=caps.max_image_extent.height)
                    .contains(&cfg.height)
                || !khr
                    .get_physical_device_surface_formats(physical, raw)
                    .ok()?
                    .iter()
                    .any(|f| f.format == format && f.color_space == space)
            {
                return None;
            }
            let mut count = (cfg.desired_maximum_frame_latency + 1).max(caps.min_image_count);
            if caps.max_image_count != 0 {
                count = count.min(caps.max_image_count);
            }
            let create = vk::SwapchainCreateInfoKHR::default()
                .surface(raw)
                .old_swapchain(old.map_or(vk::SwapchainKHR::null(), |s| s.owner.swap))
                .min_image_count(count)
                .image_format(format)
                .image_color_space(space)
                .image_extent(extent)
                .image_array_layers(1)
                .image_usage(usage)
                .pre_transform(caps.current_transform)
                .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                .present_mode(present_mode)
                .clipped(false);
            let swap = loader.create_swapchain(&create, None).ok()?;
            let mut owner = Owner {
                _surface: surface.clone(),
                vk,
                loader,
                swap,
                signals: Vec::new(),
                acquires: Vec::new(),
            };
            let images = owner.loader.get_swapchain_images(swap).ok()?;
            for _ in &images {
                owner
                    .acquires
                    .push(owner.vk.create_semaphore(&Default::default(), None).ok()?);
                owner
                    .signals
                    .push(owner.vk.create_semaphore(&Default::default(), None).ok()?);
            }
            let owner = Arc::new(owner);
            let size = crate::texture::extent_2d([cfg.width, cfg.height]);
            let image_usage =
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST;
            #[cfg(test)]
            let image_usage = image_usage | wgpu::TextureUsages::COPY_SRC;
            let desc = wgpu::TextureDescriptor {
                label: Some("Plico preserved Wayland image"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: cfg.format,
                usage: image_usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            };
            let hal_usage = wgpu::TextureUses::COLOR_TARGET
                | wgpu::TextureUses::PRESENT
                | wgpu::TextureUses::COPY_DST;
            #[cfg(test)]
            let hal_usage = hal_usage | wgpu::TextureUses::COPY_SRC;
            let haldesc = wgpu::hal::TextureDescriptor {
                label: desc.label,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: desc.dimension,
                format: desc.format,
                usage: hal_usage,
                memory_flags: wgpu::hal::MemoryFlags::empty(),
                texture_binding_view_dimension: None,
                view_formats: Vec::new(),
            };
            let incremental_present = d
                .enabled_device_extensions()
                .contains(&ash::khr::incremental_present::NAME);
            let queue = d.raw_queue();
            // Each VkImage has exactly one matching wgpu texture and tracker
            // for its whole lifetime. The first use always fills the image.
            let textures: Vec<_> = images
                .into_iter()
                .map(|image| {
                    let guard = owner.clone();
                    d.texture_from_raw(
                        image,
                        &haldesc,
                        Some(Box::new(move || drop(guard))),
                        wgpu::hal::vulkan::TextureMemory::External,
                    )
                })
                .collect();
            drop(d);
            let images = textures
                .into_iter()
                .map(|t| SwapImage {
                    view: None,
                    texture: dev.create_texture_from_hal::<Vulkan>(
                        t,
                        &desc,
                        wgpu::TextureUses::UNINITIALIZED,
                        false,
                    ),
                })
                .collect();
            tracing::debug!("using preserved Wayland Vulkan images");
            Some(Self {
                history: Default::default(),
                incremental_present,
                #[cfg(test)]
                capture: None,
                frame: 0,
                consumed: vec![None; owner.acquires.len()],
                queue,
                images,
                owner,
                device: dev.clone(),
            })
        }
    }

    fn present(
        &self,
        index: u32,
        renderer: &crate::Renderer,
    ) -> std::result::Result<bool, vk::Result> {
        let waits = [self.owner.signals[index as usize]];
        let swaps = [self.owner.swap];
        let indices = [index];
        let mut info = vk::PresentInfoKHR::default()
            .wait_semaphores(&waits)
            .swapchains(&swaps)
            .image_indices(&indices);
        // The compositor tracks the previous present, not this image's age.
        // Give it the logical update, never the accumulated repair scissors.
        let mut rects = [vk::RectLayerKHR::default(); 8];
        let region;
        let mut regions;
        if self.incremental_present && self.history.has_baseline() {
            let mut hints = [wgpu::Rect::default(); 8];
            let damage = present_rects(renderer.presentation_damage(&mut hints), &mut rects);
            if !damage.is_empty() {
                region = vk::PresentRegionKHR::default().rectangles(damage);
                regions = vk::PresentRegionsKHR::default().regions(std::slice::from_ref(&region));
                info = info.push_next(&mut regions);
            }
        }
        // SAFETY: the event loop serializes queue access. The image's signal
        // covers all commands, even when the optional hint is absent.
        unsafe { self.owner.loader.queue_present(self.queue, &info) }
    }

    fn acquire(&self) -> std::result::Result<u32, vk::Result> {
        let o = &self.owner;
        // As in MyGO's frameSemaphores, recycle the wait semaphore only
        // after its previous submission has consumed the signal.
        if let Some(last) = &self.consumed[self.frame] {
            self.device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(last.clone()),
                    timeout: Some(std::time::Duration::from_millis(16)),
                })
                .map_err(|err| match err {
                    wgpu::PollError::Timeout => vk::Result::TIMEOUT,
                    _ => vk::Result::ERROR_UNKNOWN,
                })?;
        }
        // SAFETY: this slot is free, and the submission waits before any
        // image barrier, transfer or render pass can execute.
        unsafe {
            let (index, _) = o.loader.acquire_next_image(
                o.swap,
                16_000_000,
                o.acquires[self.frame],
                vk::Fence::null(),
            )?;
            Ok(index)
        }
    }
}

struct PendingSync<'a> {
    queue: &'a wgpu::Queue,
    wait: vk::Semaphore,
    signal: vk::Semaphore,
}

impl Drop for PendingSync<'_> {
    fn drop(&mut self) {
        // SAFETY: both handles belong to the live private Vulkan device.
        if let Some(queue) = unsafe { self.queue.as_hal::<Vulkan>() } {
            queue.remove_wait_semaphore(self.wait);
            queue.remove_signal_semaphore(self.signal);
        }
    }
}

impl WgpuWindow {
    pub(super) fn retire_preserved(&mut self, error: Option<vk::Result>) -> Result<bool> {
        tracing::warn!(?error, "retiring preserved Vulkan surface");
        self.renderer.invalidate_scene_damage();
        self.swap = None;
        self.retained_size = None;
        self.direct_frame = None;
        if !self.device.is_available() || error == Some(vk::Result::ERROR_DEVICE_LOST) {
            return Ok(false);
        }
        if error == Some(vk::Result::ERROR_SURFACE_LOST_KHR) {
            self.surface = Arc::new(Self::create_window_surface(
                &self.gpu_pool.instance,
                self.window.clone(),
            )?);
        }
        self.configure_window_surface()?;
        Ok(false)
    }

    pub(super) fn present_preserved(
        &mut self,
        mut plan: SceneFramePlan,
        initial: bool,
    ) -> Result<bool> {
        let primed = if initial {
            let encoder = self.renderer.prime_scene_plan(plan.clone())?;
            self.initial_frame_ready = true;
            self.window.show();
            Some(encoder)
        } else {
            None
        };
        let swap = self.swap.as_mut().unwrap();
        #[cfg(feature = "profiling")]
        let started = self.probe.map(|_| std::time::Instant::now());
        let index = match swap.acquire() {
            Ok(index) => index,
            Err(vk::Result::TIMEOUT | vk::Result::NOT_READY) => {
                self.renderer.invalidate_scene_damage();
                return Ok(false);
            }
            Err(error) => return self.retire_preserved(Some(error)),
        };
        #[cfg(feature = "profiling")]
        if let Some(started) = started {
            self.timings.acquire_ms = Some(started.elapsed().as_secs_f64() * 1e3);
        }
        let slot = index as usize;
        let image = &mut swap.images[slot];
        let texture = &image.texture;
        let direct = !initial && plan.supports_preserved_target();
        let mut encoder = if direct {
            let repaired = swap.history.repair(slot, &plan);
            let view = image
                .view
                .get_or_insert_with(|| texture.create_view(&Default::default()));
            self.renderer.encode_scene_target(
                &repaired,
                Some(crate::renderer::Drawable {
                    view,
                    updates: None,
                    preserved: true,
                }),
            )?
        } else {
            // Backdrop reads need a sampleable target, not a new swapchain.
            // Direct frames may have changed arbitrary parts of the window
            // since the last offscreen draw, across multiple image rotations.
            let mut encoder = if let Some(encoder) = primed {
                encoder
            } else {
                if self.direct_frame.is_some() {
                    plan.require_full_redraw();
                }
                self.renderer.encode_scene_target(&plan, None)?
            };
            self.renderer.encode_present_copy(&mut encoder, texture);
            encoder
        };
        // Unlike read_retained_rgba, sample the actual acquired image
        // before presentation, including pixels preserved from older frames.
        #[cfg(test)]
        if let Some((layout, buffer)) = &swap.capture {
            layout.copy(&mut encoder, texture, buffer);
        }
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture,
                selector: None,
                state: wgpu::TextureUses::PRESENT,
            }),
        );
        let o = &swap.owner;
        let sem = o.signals[slot];
        let pending = PendingSync {
            queue: &self.device.queue,
            wait: o.acquires[swap.frame],
            signal: sem,
        };
        // SAFETY: no other thread can submit on the private queue. On
        // failure the guard removes both operations before retiring the images.
        unsafe {
            let queue = pending.queue.as_hal::<Vulkan>().unwrap();
            queue.add_wait_semaphore(pending.wait, None, vk::PipelineStageFlags::TOP_OF_PIPE);
            queue.add_signal_semaphore(sem, None);
        }
        let submitted = self
            .renderer
            .submit_present_commands(encoder, std::time::Instant::now())?;
        drop(pending);
        swap.consumed[swap.frame] = submitted;
        swap.frame = (swap.frame + 1) % swap.consumed.len();
        self.flights.submitted(&self.device.queue);
        if let Some(feedback) = &mut self.feedback {
            feedback.request(
                #[cfg(feature = "profiling")]
                self.probe,
            );
        }
        self.window.pre_present_notify();
        #[cfg(feature = "profiling")]
        let present_started = self.probe.map(|_| std::time::Instant::now());
        let result = swap.present(index, &self.renderer);
        #[cfg(feature = "profiling")]
        if let Some(started) = present_started {
            self.timings.queue_present_ms = Some(started.elapsed().as_secs_f64() * 1e3);
        }
        if let Err(error) = result {
            return self.retire_preserved(Some(error));
        }
        swap.history.presented(slot, &mut plan);
        self.retained_size = Some([self.config.width, self.config.height]);
        self.direct_frame = direct.then_some(plan);
        Ok(true)
    }
}

// Missing or unrepresentable regions mean full presentation. Never truncate
// a hint, since a compositor may leave all other pixels untouched.
fn present_rects<'a>(
    damage: &[wgpu::Rect<u32>],
    scratch: &'a mut [vk::RectLayerKHR],
) -> &'a [vk::RectLayerKHR] {
    let Some(rects) = scratch.get_mut(..damage.len()) else {
        return &[];
    };
    for (rect, hint) in rects.iter_mut().zip(damage) {
        let (Ok(x), Ok(y)) = (i32::try_from(hint.x), i32::try_from(hint.y)) else {
            return &[];
        };
        *rect = vk::RectLayerKHR {
            offset: vk::Offset2D { x, y },
            extent: vk::Extent2D {
                width: hint.w,
                height: hint.h,
            },
            layer: 0,
        };
    }
    rects
}

#[test]
fn incremental_present_never_truncates_damage() {
    let mut scratch = [vk::RectLayerKHR::default(); 2];
    let damage = [[0, 10, 12, 11], [79, 10, 14, 11]].map(|[x, y, w, h]| wgpu::Rect { x, y, w, h });
    let rects = present_rects(&damage, &mut scratch);
    assert_eq!(rects.len(), 2);
    assert_eq!(rects[0].offset.y, 10);
    assert_eq!(rects[1].offset.x, 79);
    assert_eq!(rects[1].extent.width, 14);
    assert_eq!(rects[1].extent.height, 11);
    assert_eq!(rects[1].layer, 0);
    assert!(present_rects(&damage, &mut scratch[..1]).is_empty());
    assert!(present_rects(&[], &mut scratch).is_empty());
    assert!(
        present_rects(
            &[wgpu::Rect {
                x: u32::MAX,
                y: 0,
                w: 1,
                h: 1
            }],
            &mut scratch
        )
        .is_empty()
    );
}
