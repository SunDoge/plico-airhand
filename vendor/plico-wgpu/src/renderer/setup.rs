use super::*;
use crate::bindings;

/// `PLICO_GPU_TIMER=1` requests timestamp queries for ad-hoc frame profiling.
fn gpu_timer_requested() -> bool {
    std::env::var_os("PLICO_GPU_TIMER").is_some_and(|value| value != "0")
}

fn gpu_stage_timer_requested() -> bool {
    matches!(
        std::env::var("PLICO_GPU_TIMER").as_deref(),
        Ok("layers" | "draws")
    )
}

fn power_preference() -> wgpu::PowerPreference {
    match std::env::var("PLICO_POWER_PREFERENCE")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "high" | "high-performance" | "highperformance" => wgpu::PowerPreference::HighPerformance,
        "none" => wgpu::PowerPreference::None,
        _ => wgpu::PowerPreference::LowPower,
    }
}

impl Renderer {
    /// Clone the device handles required by a framework external-surface
    /// producer. Queue submission ordering remains owned by this renderer.
    pub fn external_gpu_context(&self) -> crate::ExternalGpuContext {
        crate::ExternalGpuContext {
            device: self.device.clone(),
            queue: self.queue.clone(),
            adapter: self.info.clone(),
            native_display: None,
        }
    }

    pub async fn new() -> Result<Self> {
        // Share the backend instance across default renderers. Besides avoiding
        // repeated backend discovery, this serializes Vulkan-loader startup.
        // wasm holds no static: the instance is not Send+Sync there (JS
        // objects bound to the main thread), so a shared OnceLock cannot hold.
        #[cfg(not(target_arch = "wasm32"))]
        let instance = {
            static INSTANCE: std::sync::OnceLock<wgpu::Instance> = std::sync::OnceLock::new();
            INSTANCE.get_or_init(|| wgpu::Instance::new(crate::instance_descriptor()))
        };
        #[cfg(target_arch = "wasm32")]
        let instance = &wgpu::Instance::new(crate::instance_descriptor());
        Self::new_compatible(instance, None, false).await
    }
    /// Headless renderer requesting timestamp queries for GPU regression tests.
    /// Check supports_gpu_timing before collecting samples.
    pub async fn new_profiled() -> Result<Self> {
        let instance = wgpu::Instance::new(crate::instance_descriptor());
        Self::new_compatible(&instance, None, true).await
    }

    /// Select an adapter compatible with the window surface before allocating resources.
    pub async fn new_for_surface(
        instance: &wgpu::Instance,
        surface: &wgpu::Surface<'_>,
    ) -> Result<Self> {
        Self::new_compatible(instance, Some(surface), false).await
    }
    pub(super) async fn new_compatible(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
        profiling: bool,
    ) -> Result<Self> {
        let (adapter, device, queue) = Self::request_gpu(instance, surface, profiling).await?;
        Self::from_device(adapter, device, queue).await
    }

    pub(crate) async fn request_gpu(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
        profiling: bool,
    ) -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue)> {
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: power_preference(),
                compatible_surface: surface,
                ..Default::default()
            })
            .await
            .context(crate::AdapterSnafu)?;
        let info = adapter.get_info();
        let mut features = wgpu::Features::empty();
        if profiling || gpu_timer_requested() {
            features |= wgpu::Features::TIMESTAMP_QUERY;
        }
        if gpu_stage_timer_requested() {
            features |= adapter.features() & wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
        }
        if std::env::var("PLICO_GPU_TIMER").as_deref() == Ok("draws") {
            features |= adapter.features() & wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES;
        }
        let integrated_vulkan = info.backend == wgpu::Backend::Vulkan
            && info.device_type == wgpu::DeviceType::IntegratedGpu;
        if integrated_vulkan {
            features |= wgpu::Features::MAPPABLE_PRIMARY_BUFFERS;
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("Plico experimental quad renderer"),
                required_limits: if info.backend == wgpu::Backend::Gl {
                    wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
                } else {
                    // Keep WebGPU limits where available. Android Vulkan adapters
                    // may have smaller compute groups and color-attachment budgets
                    // while still supporting our 8x8 kernels and single color target.
                    wgpu::Limits::default().or_worse_values_from(&adapter.limits())
                },
                required_features: adapter.features() & features,
                // A desktop UI on shared memory rarely fills Vulkan's
                // default large allocation blocks. Keep host-owned devices
                // and other platforms on their existing allocation policy.
                memory_hints: if cfg!(target_os = "linux") && integrated_vulkan {
                    wgpu::MemoryHints::MemoryUsage
                } else {
                    wgpu::MemoryHints::Performance
                },
                ..Default::default()
            })
            .await
            .context(crate::DeviceSnafu)?;
        Ok((adapter, device, queue))
    }
    /// Build GPU resources on a host-owned device and queue.
    ///
    /// All three handles must originate from the same adapter/device. The host
    /// retains ownership of window acquisition, submission ordering and presentation.
    pub async fn from_device(
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
    ) -> Result<Self> {
        let pipelines = DevicePipelines::new(&device).await?;
        Ok(Self::with_pipelines(
            adapter,
            device,
            queue,
            std::rc::Rc::new(pipelines),
            true,
        ))
    }

    pub(crate) fn with_pipelines(
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        pipelines: std::rc::Rc<DevicePipelines>,
        compiled_defaults: bool,
    ) -> Self {
        let info = adapter.get_info();
        let atlas_texture =
            crate::texture::AtlasTexture::new(&device, pipelines.atlas_layout.clone());
        let frame = FrameUniform::new(&device, "quad frame");
        let bind = bindings::group(
            &device,
            None,
            &pipelines.frame_layout,
            [frame.buffer.as_entire_binding()],
        );
        let capacity = INITIAL_INSTANCE_CAPACITY;
        let instances = Self::instance_buffer(&device, capacity);
        let gpu_timer = gpu_timer::GpuTimer::new(&device, gpu_stage_timer_requested());
        // A storage-capable color target saved memory on a discrete GPU, but
        // raised paced completion misses on the integrated GPU we measured.
        let in_place_foreground_blur = info.device_type == wgpu::DeviceType::DiscreteGpu;
        Self {
            pipeline: pipelines.default_pipeline.clone(),
            material_module: pipelines.default_module.clone(),
            images: crate::image::ImageCache::with_samplers(pipelines.image_samplers.clone()),
            pipelines,
            device,
            queue,
            info,
            adapter,
            blitter: None,
            backdrop_compositor: None,
            backdrop_prefilter: None,
            backdrop_batch_prefilter: None,
            backdrop_gaussian: None,
            backdrop_read_keys: Default::default(),
            backdrop_pool: Default::default(),
            force_separate_backdrops: false,
            force_generic_backdrop: false,
            frame,
            bind,
            plus_pipeline: None,
            erase_pipeline: None,
            #[cfg(test)]
            class_pipelines_pending: false,
            force_general: false,
            #[cfg(test)]
            profile_no_clip_skip: false,
            source: DEFAULT_MATERIAL.into(),
            target: None,
            startup_instances: instances.clone(),
            instances,
            capacity,
            pass_scratch: PassScratch::default(),
            layer_pass_scratch: Vec::new(),
            occlusion_scratch: Vec::new(),
            force_no_occlusion_culling: false,
            force_no_ring_splitting: false,
            force_no_analytic_clip_reduction: false,
            #[cfg(test)]
            force_full_opacity_pass: false,
            #[cfg(test)]
            force_cpu_path_gradients: false,
            inherited_backdrop: None,
            backdrop_contexts: Vec::new(),
            context_charged: Vec::new(),
            compilations: usize::from(compiled_defaults),
            #[cfg(all(
                feature = "system-text",
                any(target_os = "linux", target_os = "macos", target_os = "windows")
            ))]
            paragraphs: None,
            #[cfg(all(target_arch = "wasm32", feature = "web"))]
            web_paragraphs: None,
            prepared_cache: crate::scene::PreparedCache::default(),
            scene_preparations: 0,
            scene_cache_hits: 0,
            scene_damage: {
                let mut tracker = plico_renderer::damage::SceneDamageTracker::default();
                tracker.set_clip_strip_damage(true);
                tracker
            },
            scene_background: None,
            path_masks: None,
            svgs: Default::default(),
            paths: Default::default(),
            glyphs: Default::default(),
            positioned_glyph_atlas: None,
            positioned_glyph_atlas_height: crate::positioned_glyph_atlas::INITIAL_HEIGHT,
            masks: Default::default(),
            scene_prepare_depth: 0,
            layer_depth: 0,
            blur: None,
            in_place_foreground_blur,
            frame_layer_bytes: 0,
            layer_pool: Vec::new(),
            frame_layer_rasters: Default::default(),
            layer_raster_frame: 0,
            frame_layer_content: Default::default(),
            layer_content_scratch: Default::default(),
            layer_atlas: None,
            #[cfg(test)]
            force_separate_layers: false,
            #[cfg(test)]
            force_layer_repaint: false,
            layer_used: Vec::new(),
            pending_layer_writes: Vec::new(),
            layer_allocations: 0,
            layer_reuses: 0,
            filter_allocations: 0,
            filter_reuses: 0,
            effects: None,
            frame_effect_draws: 0,
            frame_effect_bytes: 0,
            batch_stats: Default::default(),
            frame_budget: plico_renderer::FrameBudgetSample::default(),
            gpu_timer,
            pending_gpu_slot: None,
            frame_prefix_commands: Vec::new(),
            baseline: None,
            fragments: None,
            instance_upload: None,
            atlas_texture,
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            atlas: None,
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            text_stats: Default::default(),
        }
    }
    pub fn adapter_info(&self) -> &wgpu::AdapterInfo {
        &self.info
    }
    /// Successful pipeline compilations, for checking that frames do not recompile shaders.
    pub fn pipeline_compilations(&self) -> usize {
        self.compilations
    }
    /// Draw every class through the general shader instead of the specialized
    /// plain/fill/shadow pipelines, so tests and measurements can compare them
    /// (mygo's NoClasses). Pixels must be identical either way.
    pub fn force_general_pipelines(&mut self, force: bool) {
        self.force_general = force;
    }
    #[cfg(test)]
    #[track_caller]
    pub(crate) fn test_pair() -> (Self, Self) {
        crate::render_fixture::renderer_pair()
    }

    #[cfg(test)]
    #[track_caller]
    pub(crate) fn layer_test_pair() -> (Self, Self) {
        let (atlas, mut separate) = Self::test_pair();
        separate.force_separate_layers = true;
        (atlas, separate)
    }

    #[cfg(test)]
    pub(crate) fn wait_for_class_pipelines(&self) {
        for pipeline in self.pipelines.classes.iter() {
            pipeline.wait();
        }
    }
    #[cfg(test)]
    pub(crate) fn wait_for_path_gradient_pipeline(&self) {
        self.pipelines.classes[PipelineClass::PathGradient.slot().unwrap()].wait();
    }
    /// Disable conservative painter-order occlusion culling for pixel and
    /// performance comparisons (MyGO's `NoCull`).
    pub fn force_no_occlusion_culling(&mut self, force: bool) {
        self.force_no_occlusion_culling = force;
    }

    /// Disable MyGO-style scissor splitting for large border-only quads.
    /// This comparison switch preserves identical pixels and is intended for
    /// renderer profiling rather than application policy.
    pub fn force_no_ring_splitting(&mut self, force: bool) {
        self.force_no_ring_splitting = force;
    }
    /// Retain pixel masks for rounded leaf clips, for performance/quality A/Bs.
    pub fn force_no_analytic_clip_reduction(&mut self, force: bool) {
        if self.force_no_analytic_clip_reduction != force {
            self.force_no_analytic_clip_reduction = force;
            self.prepared_cache.clear();
            self.invalidate_scene_damage();
        }
    }
    /// Publish class pipelines completed by the native background warmer.
    /// Frames encoded before a class arrives use the general pipeline.
    /// Disable same-stage backdrop batching for pixel/performance comparisons.
    pub fn force_separate_backdrops(&mut self, force: bool) {
        self.force_separate_backdrops = force;
    }
    /// Disable framework-owned fixed backdrop filters for A/B comparisons.
    pub fn force_generic_backdrop(&mut self, force: bool) {
        if self.force_generic_backdrop != force {
            self.force_generic_backdrop = force;
            self.invalidate_scene_damage();
        }
    }
    /// Runtime shader replacement. Invalid input preserves the last working pipeline.
    /// Loading the same source again is a no-op. No Rust compilation is involved.
    pub async fn set_material(&mut self, material: &str) -> Result<bool> {
        if material == self.source {
            return Ok(false);
        }
        if material == DEFAULT_MATERIAL {
            self.pipeline = self.pipelines.default_pipeline.clone();
            self.material_module = self.pipelines.default_module.clone();
        } else {
            let (shader, pipeline) =
                DevicePipelines::compile_material(&self.device, &self.pipelines.layout, material)
                    .await?;
            self.pipeline = pipeline;
            self.material_module = shader;
            self.compilations += 1;
        }
        self.plus_pipeline = None;
        self.erase_pipeline = None;
        self.source = material.into();
        self.scene_damage
            .set_clip_strip_damage(material == DEFAULT_MATERIAL);
        {
            // The same declaration may produce different pixels under a new
            // material. Neither old layer pixels nor scene equality prove reuse.
            self.trim_layer_pool();
            self.invalidate_scene_damage();
        }
        Ok(true)
    }
    fn blend_pipeline(
        &mut self,
        component: wgpu::BlendComponent,
        erase: bool,
    ) -> wgpu::RenderPipeline {
        let needs_compile = || {
            DevicePipelines::quad_pipeline(
                &self.device,
                &self.pipelines.layout,
                &self.material_module,
                ("vs_main", "fs_main"),
                &wgpu::BlendState {
                    color: component,
                    alpha: component,
                },
                "Plico SDF quads",
            )
        };
        if self.source == DEFAULT_MATERIAL {
            let cache = if erase {
                &self.pipelines.erase
            } else {
                &self.pipelines.plus
            };
            let mut compiled = false;
            let pipeline = cache
                .get_or_init(|| {
                    compiled = true;
                    needs_compile()
                })
                .clone();
            self.compilations += usize::from(compiled);
            pipeline
        } else {
            let pipeline = needs_compile();
            self.compilations += 1;
            pipeline
        }
    }

    pub(super) fn ensure_plus_pipeline(&mut self) {
        if self.plus_pipeline.is_none() {
            self.plus_pipeline = Some(self.blend_pipeline(
                wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
                false,
            ));
        }
    }

    pub(super) fn ensure_erase_pipeline(&mut self) {
        if self.erase_pipeline.is_none() {
            self.erase_pipeline = Some(self.blend_pipeline(
                wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Zero,
                    dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                    operation: wgpu::BlendOperation::Add,
                },
                true,
            ));
        }
    }

    pub(super) fn instance_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Plico quad instances"),
            size: (capacity * std::mem::size_of::<Instance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }
    pub(super) fn target(&mut self, size: [u32; 2], extra_usage: wgpu::TextureUsages) {
        if self.target.as_ref().is_some_and(|target| {
            target.size == size && target.texture.usage().contains(extra_usage)
        }) {
            return;
        }
        let root = self.layer_depth == 0;
        if root && let Some(blitter) = &mut self.blitter {
            blitter.clear_source();
        }
        let [width, height] = size;
        let texture = crate::texture::create_2d(
            &self.device,
            Some("Plico quad offscreen target"),
            crate::texture::extent_2d([width, height]),
            1,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING
                | extra_usage,
        );
        let pitch = (width * 4).div_ceil(256) * 256;
        let view = texture.create_view(&Default::default());
        self.target = Some(Target {
            texture,
            view,
            readback: None,
            size,
            pitch,
        });
    }
}
