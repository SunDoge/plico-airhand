use crate::{DEFAULT_MATERIAL, Error, Quad, Result, scene::DrawSource};
use snafu::ResultExt;
use web_time::Instant;

const INITIAL_INSTANCE_CAPACITY: usize = 64;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Instance {
    rect: [f32; 4],
    color: [f32; 4],
    color2: [f32; 4],
    border: [f32; 4],
    config: [f32; 4],
    clip: [f32; 4],
    uv: [f32; 4],
    gradient: [f32; 4],
    clip_params: [f32; 4],
    mask_rect: [f32; 4],
    radii: [f32; 4],
}

impl Instance {
    const VIDEO: f32 = 9.;
    const OUTER_SHADOW: f32 = 10.;
    // This slot is otherwise only used by the image branch of the quad shader.
    const ERASE: f32 = 2.;
    // For images, config.y selects additive blending (1) or a coverage ring (-1).
    const COVERAGE_RING: f32 = -1.;

    fn vertex_count(&self) -> u32 {
        if (self.config[2] == 4. && self.config[1] == Self::COVERAGE_RING)
            || (self.config[2] == Self::OUTER_SHADOW && self.uv[2] > self.uv[0])
        {
            24
        } else {
            6
        }
    }

    fn erases(&self) -> bool {
        self.clip_params[3] == Self::ERASE
    }
}

/// CPU-only draw metadata. Scissors are target-relative `[x, y, width,
/// height]`; keeping them out of `Instance` avoids charging every GPU draw
/// for the uncommon clipped draws.
struct PreparedInstances {
    instances: Vec<Instance>,
    scissors: Vec<InstanceScissor>,
}

#[derive(Clone, Copy, Default)]
enum InstanceScissor {
    #[default]
    None,
    Bounds([u32; 4]),
    InsideDamage(u8),
}

impl InstanceScissor {
    fn bounds(self) -> Option<[u32; 4]> {
        match self {
            Self::Bounds(bounds) => Some(bounds),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct OcclusionInfo {
    visible: Option<[f32; 4]>,
    opaque: Option<[f32; 4]>,
    barrier: bool,
    culled: bool,
}

/// Per-corner radii as the shader draws them: nonnegative and shrunk so that
/// adjacent corners on an edge never overlap (the CSS proportional rule).
/// Uniform single-radius quads pass through unchanged.
fn shrink_radii(size: [f32; 2], radii: [f32; 4]) -> [f32; 4] {
    let factor = |sum: f32, edge: f32| {
        if sum > edge && sum > 0. {
            edge / sum
        } else {
            1.
        }
    };
    let [width, height] = size;
    let top = factor(radii[0] + radii[1], width);
    let bottom = factor(radii[3] + radii[2], width);
    let right = factor(radii[1] + radii[2], height);
    let left = factor(radii[0] + radii[3], height);
    [
        radii[0] * top.min(left),
        radii[1] * top.min(right),
        radii[2] * bottom.min(right),
        radii[3] * bottom.min(left),
    ]
}
/// Window drawables have different preservation contracts. Ordinary surface
/// views are always fresh, even when the driver reuses the same image.
#[derive(Clone, Copy)]
pub(crate) struct Drawable<'a> {
    pub view: &'a wgpu::TextureView,
    pub preserved: bool,
    /// Changed slots in the retained root instance stream, in painter order.
    pub updates: Option<&'a [std::ops::Range<usize>]>,
}

struct Target {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    readback: Option<wgpu::Buffer>,
    size: [u32; 2],
    pitch: u32,
}
struct LayerRaster {
    image: std::rc::Rc<crate::image::GpuImage>,
    view: wgpu::TextureView,
}
struct FrameUniform {
    buffer: wgpu::Buffer,
    last: Option<[u32; 8]>,
}
impl FrameUniform {
    const SIZE: u64 = std::mem::size_of::<[f32; 8]>() as u64;

    fn new(device: &wgpu::Device, label: &str) -> Self {
        Self {
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: Self::SIZE,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            last: None,
        }
    }

    fn write(&mut self, queue: &wgpu::Queue, values: [f32; 8]) -> u64 {
        let bits = bytemuck::cast(values);
        if self.last == Some(bits) {
            return 0;
        }
        queue.write_buffer(&self.buffer, 0, bytemuck::bytes_of(&bits));
        self.last = Some(bits);
        Self::SIZE
    }
}
/// CPU staging and bindings for one active color target. Saved slots keep
/// allocation capacity between encodes and give up all resource ownership.
#[derive(Default)]
struct PassScratch {
    // Empty between passes. Never keep references to a frame's draws.
    selected: Vec<crate::Draw<'static>>,
    instances: Vec<Instance>,
    scissors: Vec<InstanceScissor>,
    images: Vec<std::rc::Rc<crate::image::GpuImage>>,
    image_slots: rustc_hash::FxHashMap<usize, usize>,
    backdrops: Vec<plico_renderer::ShaderEffect>,
    deferred_layers: Vec<crate::scene::PreparedLayer>,
}
impl PassScratch {
    fn instance_bytes(&self) -> usize {
        self.selected.capacity() * std::mem::size_of::<crate::Draw>()
            + self.instances.capacity() * std::mem::size_of::<Instance>()
            + self.scissors.capacity() * std::mem::size_of::<InstanceScissor>()
    }
    fn recycle_selection(&mut self, mut draws: Vec<crate::Draw<'_>>) {
        // Bound idle storage after an unusually large partial redraw.
        if draws.capacity() * std::mem::size_of::<crate::Draw>() > 256 * 1024 {
            return;
        }
        draws.clear();
        // In-place collect reuses the allocation for the same layout. Mapping
        // the empty iterator severs the frame lifetime without a pointer cast.
        self.selected = draws.into_iter().map(|_| unreachable!()).collect();
    }
    fn clear_images(&mut self) {
        self.image_slots.clear();
        self.images.clear();
    }
    fn clear_references(&mut self) {
        self.clear_images();
        self.backdrops.clear();
        self.deferred_layers.clear();
    }
}

struct LayerBuffers {
    frame: FrameUniform,
    bind: wgpu::BindGroup,
    instances: wgpu::Buffer,
    capacity: usize,
}
struct LayerTarget {
    target: Target,
    last_used_frame: u64,
    image: std::rc::Rc<crate::image::GpuImage>,
    blur: Option<(crate::blur::Workspace, std::rc::Rc<crate::image::GpuImage>)>,
    buffers: LayerBuffers,
    contents: Option<layers::LayerContents>,
}
impl LayerTarget {
    fn bytes(&self) -> u64 {
        let planes = match &self.blur {
            Some((workspace, _)) if workspace.output == self.target.texture => 2,
            Some(_) => 3,
            None => 1,
        };
        let textures = u64::from(self.target.size[0]) * u64::from(self.target.size[1]) * 4 * planes;
        let buffers =
            (self.buffers.capacity * std::mem::size_of::<Instance>()) as u64 + FrameUniform::SIZE;
        textures + buffers
    }
}
/// Cumulative layer allocation work and currently retained pool payload.
#[derive(Clone, Copy, Debug, Default)]
pub struct LayerPoolStats {
    pub allocations: u64,
    /// Reuses of a pooled color target, including sampling a submitted raster.
    pub reuses: u64,
    /// Cumulative foreground blur workspaces.
    pub filter_allocations: u64,
    /// Cumulative blur workspace reuses.
    pub filter_reuses: u64,
    pub entries: usize,
    pub retained_bytes: u64,
    pub backdrop_context_entries: usize,
    pub backdrop_context_bytes: u64,
    /// Snapshot textures retained for ordinary and grouped backdrop readers.
    pub backdrop_entries: usize,
    pub backdrop_bytes: u64,
    /// Cumulative snapshot texture creations and cross-frame reuses.
    pub backdrop_allocations: u64,
    pub backdrop_reuses: u64,
    /// Retained backdrop group uniform buffers and cumulative use.
    pub backdrop_uniform_entries: usize,
    pub backdrop_uniform_allocations: u64,
    pub backdrop_uniform_reuses: u64,
    /// Small effect-parameter buffers used by fused direct backdrop draws.
    pub backdrop_effect_uniform_entries: usize,
    pub backdrop_effect_uniform_allocations: u64,
    pub backdrop_effect_uniform_reuses: u64,
}
/// Work encoded by the most recent root scene attempt, including child layers.
/// Counts exclude effect/blur pipelines, target readback and presentation blits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameBatchStats {
    /// Instances prepared across scene color passes, before scissor replays.
    pub instances: u64,
    /// Instanced scene draw calls (each damage scissor replay counts).
    pub draw_calls: u64,
    /// Draw calls through the specialized plain-fill pipeline.
    pub plain_draw_calls: u64,
    /// Draw calls through specialized gradient, border and contour fill pipelines.
    pub fill_draw_calls: u64,
    /// Draw calls through the specialized box-shadow pipeline.
    pub shadow_draw_calls: u64,
    /// Monochrome glyph draws, including runs joined with plain fills.
    pub glyph_draw_calls: u64,
    /// Draw calls through the specialized color-glyph pipeline.
    pub color_glyph_draw_calls: u64,
    /// Draw calls through the specialized image pipeline.
    pub image_draw_calls: u64,
    /// Painter-ordered draws omitted because a later opaque rectangle covers
    /// their complete visible bounds. Scope markers are never counted.
    pub occlusion_culled_draws: u64,
    /// Analytical or rasterized rings drawn as strips around a transparent center.
    pub ring_split_quads: u64,
    /// Prepared draws clipped by an analytical rounded rectangle instead of a
    /// sampled coverage mask.
    pub analytic_clip_draws: u64,
    /// Prepared fills and glyphs whose clip coverage is identically one.
    /// Counted before damage filtering, rather than once per scissor replay.
    pub clip_coverage_skips: u64,
    /// Scene color render passes, including isolated layers.
    pub passes: u64,
    /// First color passes for isolated layers. One shared atlas pass can
    /// initialize several layers.
    pub layer_color_passes: u64,
    /// Physical pixels in the shared layer attachment cleared this frame.
    pub layer_atlas_cleared_pixels: u64,
    /// Physical pixels copied from a previous layer attachment on atlas growth.
    pub layer_atlas_copied_pixels: u64,
    /// Queue writes that upload vertex instances for the shared layer pass.
    pub layer_atlas_instance_writes: u64,
    /// Queue writes that upload viewport uniforms for the shared layer pass.
    pub layer_atlas_uniform_writes: u64,
    /// Draw calls that paint tile content in the shared layer pass.
    pub layer_atlas_content_draws: u64,
    /// Color passes resumed after reading a fresh snapshot for a backdrop effect.
    pub backdrop_color_resumes: u64,
    /// Color passes resumed after resolving an isolated layer with a backdrop.
    pub group_color_resumes: u64,
    /// Partial-damage rectangles cleared before scene replay.
    pub clears: u64,
    /// Draw calls that clear those rectangles, excluding load-op clears.
    pub clear_draw_calls: u64,
    /// Output pixels written across both axes of foreground Gaussian filtering.
    pub foreground_filter_pixels: u64,
    /// Nominal Gaussian taps over those pixels, including transparent edges.
    pub foreground_filter_samples: u64,
    /// Backdrop snapshots encoded, including snapshots in child layers.
    pub backdrop_copies: u64,
    /// Area-reduction and Gaussian passes encoded for backdrop filters.
    pub backdrop_mip_passes: u64,
    /// Output pixels written across backdrop filter passes, excluding snapshot copies.
    pub backdrop_filter_pixels: u64,
    /// Transient backdrop texture payload encoded this frame, including all mips.
    /// Not retained cache bytes or process RSS.
    pub backdrop_bytes: u64,
    /// Backdrop texture charges by capture or read (arrays count once per
    /// capture). Use the backdrop pool stats for unique retained textures.
    pub backdrop_textures: u64,
    /// Effects sharing a same-stage backdrop capture boundary.
    pub backdrop_shared_reads: u64,
    /// Physical pixels admitted by fused backdrop-effect scissors. This is an
    /// upper bound on fragment work before rounded/mask coverage rejection.
    pub backdrop_effect_pixels: u64,
}
// Preserve scope markers while culling expensive child layers before encoding.
// The later instance filter remains useful for glyph-level pruning.
pub(crate) fn draw_intersects(draw: &crate::Draw<'_>, regions: &[[u32; 4]]) -> bool {
    draw_damage_bounds(draw).is_none_or(|bounds| rect_intersects_regions(bounds, regions))
}

pub(crate) fn draw_damage_bounds(draw: &crate::Draw<'_>) -> Option<kurbo::Rect> {
    let bounds = |rect: [f64; 4], clip: Option<[f32; 4]>| {
        let [mut x0, mut y0, mut x1, mut y1] = rect;
        if let Some([x, y, w, h]) = clip {
            x0 = x0.max(x as f64 - 1.);
            y0 = y0.max(y as f64 - 1.);
            x1 = x1.min((x + w) as f64 + 1.);
            y1 = y1.min((y + h) as f64 + 1.);
        }
        kurbo::Rect::new(x0, y0, x1, y1)
    };
    let quad = |q: &Quad| {
        let [x, y, w, h] = q.rect;
        Some(bounds(
            [
                x as f64 - 1.,
                y as f64 - 1.,
                (x + w) as f64 + 1.,
                (y + h) as f64 + 1.,
            ],
            q.clip,
        ))
    };
    match draw {
        crate::Draw::Quad(q) | crate::Draw::Erase(q) => quad(q),
        crate::Draw::Image(image)
        | crate::Draw::PositionedGlyph(crate::image::PositionedGlyph(image)) => quad(&image.quad),
        crate::Draw::CoveragePath(path) => quad(&path.quad),
        crate::Draw::ExternalImage(image) => quad(&image.quad),
        crate::Draw::Layer(layer) => quad(&layer.quad),
        crate::Draw::Effect(_, q) => quad(q),
        crate::Draw::SetMask(_) | crate::Draw::SetCoverage(_) | crate::Draw::ResetMask => None,
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        crate::Draw::Text(run) => Some(
            run.ink_bounds()
                .map_or(kurbo::Rect::ZERO, |ink| bounds(ink, run.clip)),
        ),
    }
}

pub(crate) fn rect_intersects_regions(rect: kurbo::Rect, regions: &[[u32; 4]]) -> bool {
    rect.x1 > rect.x0
        && rect.y1 > rect.y0
        && regions.iter().any(|&[x, y, w, h]| {
            rect.x0 < f64::from(x + w)
                && rect.x1 > f64::from(x)
                && rect.y0 < f64::from(y + h)
                && rect.y1 > f64::from(y)
        })
}
#[cfg(not(target_arch = "wasm32"))]
struct ClassPipelineWorker {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ClassPipelineWorker {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct Renderer {
    pipelines: std::rc::Rc<DevicePipelines>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    info: wgpu::AdapterInfo,
    adapter: wgpu::Adapter,
    blitter: Option<crate::blit::Blitter>,
    backdrop_compositor: Option<crate::backdrop_composite::Compositor>,
    backdrop_prefilter: Option<crate::backdrop_prefilter::Prefilter>,
    backdrop_batch_prefilter: Option<crate::mipmap::MipGenerator<true>>,
    pub(crate) backdrop_gaussian: Option<crate::backdrop_gaussian::GaussianBackdrops>,
    pub(crate) backdrop_read_keys: rustc_hash::FxHashMap<
        plico_renderer::ShaderEffectId,
        Option<crate::backdrop_gaussian::ReadKey>,
    >,
    pub(crate) backdrop_pool: crate::backdrop_pool::Pool,
    force_separate_backdrops: bool,
    pub(crate) force_generic_backdrop: bool,
    frame: FrameUniform,
    bind: wgpu::BindGroup,
    pipeline: wgpu::RenderPipeline,
    plus_pipeline: Option<wgpu::RenderPipeline>,
    erase_pipeline: Option<wgpu::RenderPipeline>,
    #[cfg(test)]
    class_pipelines_pending: bool,
    /// Comparison switch disabling class specialization (mygo's NoClasses).
    force_general: bool,
    #[cfg(test)]
    profile_no_clip_skip: bool,
    material_module: wgpu::ShaderModule,
    source: String,
    target: Option<Target>,
    // Retain the small startup buffer so trimming never queues a new GPU clear.
    startup_instances: wgpu::Buffer,
    instances: wgpu::Buffer,
    capacity: usize,
    inherited_backdrop: Option<crate::backdrop_context::Context>,
    backdrop_contexts: Vec<Option<crate::backdrop_context::Context>>,
    context_charged: Vec<bool>,
    pass_scratch: PassScratch,
    layer_pass_scratch: Vec<PassScratch>,
    /// Reused per-layer painter-order plans. Nested isolated layers use their
    /// own depth slot, so preparing a child cannot invalidate its parent's plan.
    occlusion_scratch: Vec<Vec<OcclusionInfo>>,
    /// Comparison switch matching MyGO's `NoCull`.
    force_no_occlusion_culling: bool,
    /// Comparison switch matching MyGO's `NoRingSplit`.
    force_no_ring_splitting: bool,
    /// Comparison switch retaining raster masks for otherwise reducible leaf
    /// rounded clips.
    pub(crate) force_no_analytic_clip_reduction: bool,
    #[cfg(test)]
    pub(crate) force_full_opacity_pass: bool,
    #[cfg(test)]
    pub(crate) force_cpu_path_gradients: bool,
    compilations: usize,
    #[cfg(all(
        feature = "system-text",
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    pub(crate) paragraphs: Option<plico_text::TextSystem>,
    #[cfg(all(target_arch = "wasm32", feature = "web"))]
    pub(crate) web_paragraphs: Option<std::rc::Rc<std::cell::RefCell<crate::web_text::Cache>>>,
    pub(crate) prepared_cache: crate::scene::PreparedCache,
    pub(crate) scene_preparations: u64,
    pub(crate) scene_cache_hits: u64,
    pub(crate) scene_damage: plico_renderer::damage::SceneDamageTracker,
    pub(crate) scene_background: Option<[f32; 4]>,
    images: crate::image::ImageCache,
    path_masks: Option<crate::path_atlas::MaskAtlas>,
    pub(crate) svgs: crate::svg::SvgCache,
    pub(crate) paths: crate::path::PathCache,
    pub(crate) glyphs: std::rc::Rc<std::cell::RefCell<crate::glyphs::GlyphCache>>,
    positioned_glyph_atlas: Option<crate::positioned_glyph_atlas::PositionedGlyphAtlas>,
    positioned_glyph_atlas_height: u32,
    pub(crate) masks: crate::mask::MaskCache,
    pub(crate) scene_prepare_depth: u8,
    layer_depth: u8,
    blur: Option<crate::blur::Blur>,
    in_place_foreground_blur: bool,
    frame_layer_bytes: u64,
    layer_pool: Vec<Option<LayerTarget>>,
    frame_layer_rasters: rustc_hash::FxHashMap<layers::LayerRasterKey, usize>,
    layer_raster_frame: u64,
    frame_layer_content: rustc_hash::FxHashMap<u64, usize>,
    layer_content_scratch: layer_content::Content,
    layer_atlas: Option<layer_atlas::LayerAtlas>,
    #[cfg(test)]
    force_separate_layers: bool,
    #[cfg(test)]
    force_layer_repaint: bool,
    layer_used: Vec<bool>,
    pending_layer_writes: Vec<usize>,
    layer_allocations: u64,
    layer_reuses: u64,
    filter_allocations: u64,
    filter_reuses: u64,
    effects: Option<crate::shader::ShaderRenderer>,
    frame_effect_draws: usize,
    frame_effect_bytes: u64,
    batch_stats: FrameBatchStats,
    frame_budget: plico_renderer::FrameBudgetSample,
    gpu_timer: Option<gpu_timer::GpuTimer>,
    pending_gpu_slot: Option<usize>,
    /// Commands that must execute before the frame encoder. This is limited to
    /// image mip generation discovered while preparing the scene; effects and
    /// isolated layers encode directly into the frame encoder.
    frame_prefix_commands: Vec<wgpu::CommandBuffer>,
    pub(crate) baseline: Option<retained::Baseline>,
    pub(crate) fragments: Option<crate::scene::fragments::Frame>,
    instance_upload: Option<wgpu::util::StagingBelt>,
    atlas_texture: crate::texture::AtlasTexture,
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    atlas: Option<plico_text::text::atlas::Atlas>,
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    text_stats: crate::text::TextStats,
}

impl Renderer {
    pub(super) fn submit_frame_commands(
        &mut self,
        mut encoder: wgpu::CommandEncoder,
    ) -> Result<Option<wgpu::SubmissionIndex>> {
        let slot = self.end_gpu_budget(&mut encoder);
        self.submit_timed_frame_commands(encoder, slot)
    }

    fn submit_timed_frame_commands(
        &mut self,
        encoder: wgpu::CommandEncoder,
        slot: Option<usize>,
    ) -> Result<Option<wgpu::SubmissionIndex>> {
        let final_command = tracing::debug_span!(target: "plico::perf", "wgpu.finish_commands")
            .in_scope(|| encoder.finish());
        let prefixes = std::mem::take(&mut self.frame_prefix_commands);
        self.frame_budget.command_buffers += prefixes.len() as u64 + 1;
        let submit_span = tracing::debug_span!(target: "plico::perf", "wgpu.queue_submit");
        let submit_guard = submit_span.enter();
        self.frame_budget.submissions += 1;
        let submission = self
            .queue
            .submit(prefixes.into_iter().chain(std::iter::once(final_command)));
        drop(submit_guard);
        #[cfg(plico_wgpu_30)]
        let submission = Some(submission);
        let submitted =
            submission.is_some() || self.adapter_info().backend == wgpu::Backend::BrowserWebGpu;
        self.finish_gpu_budget(slot, submitted);
        if !submitted {
            self.finish_layer_writes(false);
            self.backdrop_pool.discard_frame();
            self.trim_effect_cache();
            self.invalidate_scene_damage();
            return Err(Error::Submission);
        }
        if let Some(masks) = &mut self.path_masks {
            masks.unsubmitted = false;
        }
        self.images.commit_pending_mips();
        if let Some(effects) = &mut self.effects {
            effects.commit_frame();
        }
        self.finish_layer_writes(true);
        self.backdrop_pool.commit_frame();
        if let Some(gaussian) = &mut self.backdrop_gaussian {
            gaussian.commit_frame();
        }
        Ok(submission)
    }
}
/// The specialized plain-fill fragment: the strict subset of the general
/// fs_main that covers solid colors under the analytic SDF coverage and the
/// hard or antialiased clip. mygo specializes the heaviest shader paths out
/// of the instance stream most of a window is made of; this is Plico's first
/// class. Drawn pixels must be identical to the general pipeline.
const PLAIN_CLASS_SHADER: &str = r#"
struct PlainVertex {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @interpolate(flat) @location(1) size: vec2f,
    @interpolate(flat) @location(2) color: vec4f,
    @interpolate(flat) @location(6) clip: vec4f,
    @interpolate(flat) @location(9) clip_params: vec4f,
    @interpolate(flat) @location(10) mask_rect: vec4f,
    @interpolate(flat) @location(11) radii: vec4f,
}
@vertex fn vs_plain(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4f,
    @location(1) color: vec4f,
    @location(5) clip: vec4f,
    @location(6) orientation: vec4f,
    @location(8) clip_params: vec4f,
    @location(9) mask_rect: vec4f,
    @location(10) radii: vec4f,
) -> PlainVertex {
    let geometry=oriented_quad_geometry(index,rect,orientation);
    var out: PlainVertex;
    out.position=geometry.position;
    out.local=geometry.local;
    out.size=geometry.size;
    out.color=color;
    out.clip=clip;
    out.clip_params=clip_params;
    out.mask_rect=mask_rect;
    out.radii=radii;
    return out;
}
@fragment fn fs_main(input: PlainVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    let outer=coverage(input.local,input.size,input.radii);
    let alpha=input.color.a*outer*clip_alpha;
    return vec4f(input.color.rgb*alpha,alpha);
}
"#;

/// MyGO's ClassFill counterpart: gradients and borders share only analytical
/// shape/clip coverage and never compile the image, glyph, shadow or material
/// paths into their fragment pipeline.
const FILL_CLASS_SHADER: &str = r#"
struct FillVertex {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @interpolate(flat) @location(1) size: vec2f,
    @interpolate(flat) @location(2) color: vec4f,
    @interpolate(flat) @location(3) color2: vec4f,
    @interpolate(flat) @location(4) border: vec4f,
    @interpolate(flat) @location(5) config: vec4f,
    @interpolate(flat) @location(6) clip: vec4f,
    @interpolate(flat) @location(8) gradient: vec4f,
    @interpolate(flat) @location(9) clip_params: vec4f,
    @interpolate(flat) @location(10) mask_rect: vec4f,
    @interpolate(flat) @location(11) radii: vec4f,
}
@vertex fn vs_fill(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4f,
    @location(1) color: vec4f,
    @location(2) color2: vec4f,
    @location(3) border: vec4f,
    @location(4) config: vec4f,
    @location(5) clip: vec4f,
    @location(6) orientation: vec4f,
    @location(7) gradient: vec4f,
    @location(8) clip_params: vec4f,
    @location(9) mask_rect: vec4f,
    @location(10) radii: vec4f,
) -> FillVertex {
    let geometry=oriented_quad_geometry(index,rect,orientation);
    var out: FillVertex;
    out.position=geometry.position;
    out.local=geometry.local;
    out.size=geometry.size;
    out.color=color;
    out.color2=color2;
    out.border=border;
    out.config=config;
    out.clip=clip;
    out.gradient=gradient;
    out.clip_params=clip_params;
    out.mask_rect=mask_rect;
    out.radii=radii;
    return out;
}
@fragment fn fs_main(input: FillVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    let outer=coverage(input.local,input.size,input.radii);
    let width=min(input.config.y,min(input.size.x,input.size.y)*0.5);
    var fill=input.color;
    if any(input.gradient.xy!=input.gradient.zw) || input.clip_params.y>0.5 {
        let start=input.gradient.xy*input.size;
        let direction=(input.gradient.zw-input.gradient.xy)*input.size;
        let t=clamp(dot(input.local-start,direction)/max(dot(direction,direction),0.000001),0.,1.);
        fill=mix(input.color,input.color2,t);
        if input.clip_params.y>0.5 {
            let a=vec4f(input.color.rgb*input.color.a,input.color.a);
            let b=vec4f(input.color2.rgb*input.color2.a,input.color2.a);
            let premultiplied=mix(a,b,t);
            fill=vec4f(premultiplied.rgb/max(premultiplied.a,0.000001),premultiplied.a);
        }
    }
    if width<=0. {
        let alpha=fill.a*outer;
        return vec4f(fill.rgb*alpha,alpha)*clip_alpha;
    }
    let inner_size=max(input.size-2.*width,vec2f(0));
    var inner=0.;
    if all(inner_size>vec2f(0)) {
        inner=coverage(input.local-vec2f(width),inner_size,max(input.radii-vec4f(width),vec4f(0.)));
    }
    if input.clip_params.y<0. {
        return border_over_fill(fill,input.border,outer,max(outer-inner,0.),clip_alpha);
    }
    let alpha=fill.a*inner;
    let border_alpha=input.border.a*max(outer-inner,0.);
    return vec4f(fill.rgb*alpha+input.border.rgb*border_alpha,alpha+border_alpha)*clip_alpha;
}
"#;

/// MyGO's ClassShadow counterpart: outer and inset shadows keep only their
/// analytical contour/Gaussian path and shared clip coverage. A separate fragment
/// entry point handles solid contours without any Gaussian code.
const SHADOW_CLASS_SHADER: &str = r#"
struct ShadowVertex {
    @interpolate(flat) @location(1) origin: vec2f,
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @interpolate(flat) @location(2) color: vec4f,
    @interpolate(flat) @location(4) caster: vec4f,
    @interpolate(flat) @location(5) config: vec4f,
    @interpolate(flat) @location(6) clip: vec4f,
    @interpolate(flat) @location(8) gradient: vec4f,
    @interpolate(flat) @location(9) clip_params: vec4f,
    @interpolate(flat) @location(10) mask_rect: vec4f,
}
@vertex fn vs_shadow(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4f,
    @location(1) color: vec4f,
    @location(3) caster: vec4f,
    @location(4) config: vec4f,
    @location(5) clip: vec4f,
    @location(6) core: vec4f,
    @location(7) gradient: vec4f,
    @location(8) clip_params: vec4f,
    @location(9) mask_rect: vec4f,
) -> ShadowVertex {
    let geometry=image_geometry(index,rect,core,config.z == OUTER_SHADOW && core.z > core.x);
    var out: ShadowVertex;
    out.origin=rect.xy;
    out.position=geometry.position;
    out.local=geometry.local;
    out.color=color;
    out.caster=caster;
    out.config=config;
    out.clip=clip;
    out.gradient=gradient;
    out.clip_params=clip_params;
    out.mask_rect=mask_rect;
    return out;
}
@fragment fn fs_main(input: ShadowVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    if input.config.z == OUTER_SHADOW {
        let alpha = input.color.a * outer_shadow_coverage(world - input.origin, input.config, input.gradient, input.caster) * clip_alpha;
        return vec4f(input.color.rgb * alpha, alpha);
    }
    if input.config.z>=6. {
        let hole=input.gradient;
        var covered=0.;
        if all(hole.zw>vec2f(0.)) {
            if input.config.y>0. {
                covered=shadow_coverage(input.local-hole.xy,hole.zw,input.config.x,input.config.y,input.config.w);
            } else {
                covered=shadow_contour_coverage(input.local-hole.xy,hole.zw,input.config.x,input.config.w);
            }
        }
        let alpha=input.color.a*(1.-covered)*clip_alpha;
        return vec4f(input.color.rgb*alpha,alpha);
    }
    let alpha=input.color.a*shadow_coverage(
        input.local-vec2f(input.gradient.x),input.gradient.zw,input.config.x,input.gradient.y,input.config.w,
    )*clip_alpha;
    return vec4f(input.color.rgb*alpha,alpha);
}
@fragment fn fs_contour(input: ShadowVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    let size=input.gradient.zw;
    let radius=clamp(input.config.x,0.,min(size.x,size.y)*0.5);
    return contour_pixel(input.local-vec2f(input.gradient.x),size,radius,input.config.w,input.config.y,
        input.color,input.caster,input.clip_params.y<0.,clip_alpha);
}
"#;

// MyGO's joined Plain | Glyph class avoids running image and shadow code
// for rows of text interleaved with small solid shapes.
const PLAIN_GLYPH_SHADER: &str = r#"
@fragment fn fs_plain_glyph(input: Vertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    if input.config.z == 2. {
        let a=textureSampleLevel(glyph_atlas,glyph_sampler,input.uv,0.).a;
        return vec4f(input.color.rgb*a*input.color.a,a*input.color.a)*clip_alpha;
    }
    let alpha=input.color.a*coverage(input.local,input.size,input.radii);
    return vec4f(input.color.rgb*alpha,alpha)*clip_alpha;
}
"#;

/// Monochrome atlas glyphs only need tint, UV and clip coverage.
const GLYPH_CLASS_SHADER: &str = r#"
struct GlyphVertex {
    @builtin(position) position: vec4f,
    @interpolate(flat) @location(2) color: vec4f,
    @interpolate(flat) @location(6) clip: vec4f,
    @location(7) uv: vec2f,
    @interpolate(flat) @location(9) clip_params: vec4f,
    @interpolate(flat) @location(10) mask_rect: vec4f,
}
@vertex fn vs_glyph(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4f,
    @location(1) color: vec4f,
    @location(5) clip: vec4f,
    @location(6) uv: vec4f,
    @location(8) clip_params: vec4f,
    @location(9) mask_rect: vec4f,
) -> GlyphVertex {
    let geometry=quad_geometry(index,rect);
    var out: GlyphVertex;
    out.position=geometry.position;
    out.color=color;
    out.clip=clip;
    out.uv=uv.xy+geometry.local/rect.zw*uv.zw;
    out.clip_params=clip_params;
    out.mask_rect=mask_rect;
    return out;
}
@fragment fn fs_main(input: GlyphVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    let alpha=textureSampleLevel(glyph_atlas,glyph_sampler,input.uv,0.).a*input.color.a;
    return vec4f(input.color.rgb*alpha,alpha)*clip_alpha;
}
"#;

/// Color atlas glyphs preserve their premultiplied channels and apply opacity.
const COLOR_GLYPH_CLASS_SHADER: &str = r#"
struct ColorGlyphVertex {
    @builtin(position) position: vec4f,
    @interpolate(flat) @location(2) color: vec4f,
    @interpolate(flat) @location(6) clip: vec4f,
    @location(7) uv: vec2f,
    @interpolate(flat) @location(9) clip_params: vec4f,
    @interpolate(flat) @location(10) mask_rect: vec4f,
}
@vertex fn vs_color_glyph(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4f,
    @location(1) color: vec4f,
    @location(4) config: vec4f,
    @location(5) clip: vec4f,
    @location(6) uv: vec4f,
    @location(8) clip_params: vec4f,
    @location(9) mask_rect: vec4f,
) -> ColorGlyphVertex {
    let geometry=glyph_geometry(index,rect,config.w>0.);
    var out: ColorGlyphVertex;
    out.position=geometry.position;
    out.color=color;
    out.clip=clip;
    out.uv=uv.xy+geometry.local/rect.zw*uv.zw;
    out.clip_params=clip_params;
    out.mask_rect=mask_rect;
    return out;
}
@fragment fn fs_main(input: ColorGlyphVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    return textureSampleLevel(glyph_atlas,glyph_sampler,input.uv,0.)*input.color.a*clip_alpha;
}
"#;

/// Images retain only their sampling, rounded coverage and clip paths.
const IMAGE_CLASS_SHADER: &str = r#"
struct ImageVertex {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @interpolate(flat) @location(1) size: vec2f,
    @interpolate(flat) @location(2) color: vec4f,
    @interpolate(flat) @location(3) color2: vec4f,
    @interpolate(flat) @location(4) atlas_tile: vec4f,
    @interpolate(flat) @location(5) lod: f32,
    @interpolate(flat) @location(6) clip: vec4f,
    @location(7) uv: vec2f,
    @interpolate(flat) @location(8) gradient: vec4f,
    @interpolate(flat) @location(9) clip_params: vec4f,
    @interpolate(flat) @location(10) mask_rect: vec4f,
    @interpolate(flat) @location(11) radii: vec4f,
    @interpolate(flat) @location(12) third_color: vec4f,
    @interpolate(flat) @location(13) first_stop: f32,
}
@vertex fn vs_image(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4f,
    @location(1) color: vec4f,
    @location(2) color2: vec4f,
    @location(3) atlas_tile: vec4f,
    @location(4) config: vec4f,
    @location(5) clip: vec4f,
    @location(6) uv: vec4f,
    @location(7) gradient: vec4f,
    @location(8) clip_params: vec4f,
    @location(9) mask_rect: vec4f,
    @location(10) radii: vec4f,
) -> ImageVertex {
    let geometry=image_geometry(index,rect,gradient,config.y<0.);
    let world=rect.xy+geometry.local;
    var out: ImageVertex;
    out.position=geometry.position;
    out.local=geometry.local;
    out.size=rect.zw;
    out.color=color;
    out.color2=color2;
    out.atlas_tile=atlas_tile;
    out.lod=config.x;
    out.clip=clip;
    out.uv=uv.xy+geometry.local/rect.zw*uv.zw;
    if config.x<0. {
        out.uv=geometry.local/rect.zw;
    } else if clip_params.y>0.5 {
        out.uv=vec2f(uv.x*world.x+uv.z*world.y,uv.y*world.x+uv.w*world.y)+gradient.zw;
    }
    out.gradient=select(gradient,vec4f(0.),config.y<0.);
    out.clip_params=clip_params;
    out.first_stop=config.y;
    out.third_color=uv;
    out.mask_rect=mask_rect;
    out.radii=radii;
    return out;
}
@fragment fn fs_main(input: ImageVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    let sampled=sample_image(input.uv,input.local,input.gradient.xy,input.atlas_tile,
        input.clip_params.w,input.lod,input.color2.x);
    let pixel=image_color(sampled,input.color2,input.color);
    return pixel*coverage(input.local,input.size,input.radii)*clip_alpha;
}
@fragment fn fs_path_gradient(input: ImageVertex) -> @location(0) vec4f {
    let world=(input.position.xy-frame.origin.zw)+frame.origin.xy;
    let clip_alpha=clip_coverage(world,input.clip,input.clip_params,input.mask_rect);
    if clip_alpha<=0. { discard; }
    let mask=sample_image(input.uv,input.local,vec2f(0.),input.atlas_tile,-1.,0.,1.).r;
    let pixel=path_gradient_color(array(input.color,input.color2,input.third_color,input.radii),
        input.local,input.gradient,vec4f(input.first_stop,input.gradient.w,input.clip_params.yw),
        input.lod,mask);
    return pixel*coverage(input.local,input.size,vec4f(0.))*clip_alpha;
}
"#;

/// A plain fill: solid color (equal endpoint colors make the gradient mix a
/// no-op), no border, no material, and not an image/glyph/shadow instance.
/// A coverage mask is clip state and remains eligible, as in mygo's classOf.
/// Everything the general fragment does beyond the SDF and clip is absent, so
/// the specialized pipeline draws the same pixels with a much smaller shader.
/// The most pixels a run may cover for joinLast to merge it with its
/// neighbors of other classes (mygo's joinArea). On an M5 a draw call costs
/// about 1.1 µs of CPU and 0.1 µs of GPU, while a plain fill drawn through
/// the general shader costs the GPU at most 0.075 ns a pixel more: at this
/// area, the worst specialization loss equals the call it saves.
const JOIN_AREA: f32 = 128. * 128.;

/// Pixel area a run's quads cover as the vertex stage grows them (one AA
/// pixel each side). Stops early at JOIN_AREA; shadow quads already include
/// their four-sigma halo in the rect.
/// One ordered instance run to draw through a chosen pipeline.
#[derive(Clone, Copy)]
struct RunFlush {
    start: usize,
    end: usize,
    class: PipelineClass,
    plus: bool,
    erase: bool,
    texture: RunTexture,
    mask: RunMask,
    scissor: Option<[u32; 4]>,
    vertex_count: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunMask {
    None,
    Atlas,
    Image(usize),
}

impl RunMask {
    fn of(instance: &Instance) -> Self {
        let placement = instance.clip_params[2];
        if placement < 0. {
            Self::Atlas
        } else if placement > 0. {
            Self::Image(placement as usize - 1)
        } else {
            Self::None
        }
    }

    fn binding<'a>(
        self,
        fallback: &'a wgpu::BindGroup,
        atlas: Option<&'a crate::path_atlas::MaskAtlas>,
        images: &'a [std::rc::Rc<crate::image::GpuImage>],
    ) -> &'a wgpu::BindGroup {
        match self {
            Self::None => fallback,
            Self::Atlas => &atlas.expect("packed clip mask").binding.bind,
            Self::Image(slot) => &images[slot].bind,
        }
    }
}

/// Group 1 of the common quad shader. Plain geometry can inherit either
/// texture while glyphs and authored materials keep the atlas binding.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunTexture {
    Unused,
    Atlas,
    Image(usize),
    Video(usize),
}

impl RunTexture {
    fn for_instance(instance: &Instance) -> Self {
        match instance.config[2] {
            Instance::VIDEO => Self::Video(instance.config[3] as usize),
            4. => Self::Image(instance.config[3] as usize),
            // Zero denotes the native paragraph atlas. A nonzero value
            // identifies a color glyph in a retained image atlas.
            3. if instance.config[3] > 0. => Self::Image(instance.config[3] as usize - 1),
            1. | 2. | 3. => Self::Atlas,
            _ => Self::Unused,
        }
    }

    fn join(self, next: Self) -> Option<Self> {
        match (self, next) {
            (left, right) if left == right => Some(left),
            (Self::Video(_), _) | (_, Self::Video(_)) => None,
            (Self::Unused, bound) | (bound, Self::Unused) => Some(bound),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PipelineClass {
    General,
    Plain,
    Fill,
    Shadow,
    Contour,
    Glyph,
    ColorGlyph,
    Image,
    PathGradient,
    PlainGlyph,
}
type ClassPipelineSpec = (
    PipelineClass,
    &'static str,
    (&'static str, &'static str),
    &'static str,
);

impl PipelineClass {
    const COUNT: usize = 9;

    const fn slot(self) -> Option<usize> {
        match self {
            Self::General => None,
            Self::Plain => Some(0),
            Self::Fill => Some(1),
            Self::Shadow => Some(2),
            Self::Glyph => Some(3),
            Self::ColorGlyph => Some(4),
            Self::Image => Some(5),
            Self::Contour => Some(6),
            Self::PathGradient => Some(7),
            Self::PlainGlyph => Some(8),
        }
    }
}

impl FrameBatchStats {
    fn record_classes(&mut self, classes: &[u64; PipelineClass::COUNT]) {
        use PipelineClass::*;
        let count = |class: PipelineClass| classes[class.slot().unwrap()];
        self.plain_draw_calls += count(Plain);
        self.fill_draw_calls += count(Fill) + count(Contour);
        self.shadow_draw_calls += count(Shadow);
        self.glyph_draw_calls += count(Glyph) + count(PlainGlyph);
        self.color_glyph_draw_calls += count(ColorGlyph);
        self.image_draw_calls += count(Image) + count(PathGradient);
    }
}

fn run_area(instances: &[Instance], start: usize, end: usize) -> f32 {
    let mut area = 0.;
    for instance in &instances[start..end] {
        let [_, _, w, h] = instance.rect;
        area += (w + 2.) * (h + 2.);
        if area > JOIN_AREA {
            return area;
        }
    }
    area
}

fn is_plain(instance: &Instance) -> bool {
    instance.config[2] == 0. && instance.config[1] == 0. && instance.color == instance.color2
}

fn pipeline_class(instance: &Instance, force_general: bool) -> PipelineClass {
    if force_general {
        PipelineClass::General
    } else if is_plain(instance) {
        PipelineClass::Plain
    } else if instance.config[2] == 0. {
        PipelineClass::Fill
    } else if instance.config[2] == 5. && instance.gradient[1] == 0. {
        PipelineClass::Contour
    } else if instance.config[2] == 5.
        || instance.config[2] == 6.
        || instance.config[2] == Instance::OUTER_SHADOW
    {
        PipelineClass::Shadow
    } else if instance.config[2] == 2. {
        PipelineClass::Glyph
    } else if instance.config[2] == 3. {
        PipelineClass::ColorGlyph
    } else if instance.config[2] == 4. && instance.config[0] < 0. {
        PipelineClass::PathGradient
    } else if instance.config[2] == 4. {
        PipelineClass::Image
    } else {
        PipelineClass::General
    }
}

/// MyGO Builder.markFill (MIT, ee3d4bd9): leave three physical pixels for
/// the vertex AA fringe and clip coverage. Round clips can cut into that
/// margin, even when the quad fits within their bounding box. Negative
/// clip_params.x means rectangular clip coverage is identically one.
fn skip_interior_clip(instance: &mut Instance) -> bool {
    if instance.clip_params[0] >= 3. {
        return false;
    }
    let rounded = instance.clip_params[0] > 1.5;
    let eligible = if rounded {
        instance.config[2] == 3. && instance.config[3] > 0.
    } else {
        is_plain(instance)
    };
    if !eligible || instance.clip_params[2] != 0. || !(0. ..=1.).contains(&instance.color[3]) {
        return false;
    }
    let [x, y, w, h] = instance.rect;
    let [cx, cy, cw, ch] = instance.clip;
    const ROOM: f32 = 3.;
    let [left, top, right, bottom] = [x - ROOM, y - ROOM, x + w + ROOM, y + h + ROOM];
    if !(cx <= left && cy <= top && cx + cw >= right && cy + ch >= bottom) {
        return false;
    }
    if rounded {
        // Between the corner arcs on either axis, the rounded rectangle
        // covers the same pixels as its bounding rectangle.
        let [tl, tr, br, bl] = instance.mask_rect;
        let radius = [tl, tr, br, bl]
            .into_iter()
            .map(|r| if r < 0. { -r * 1.528665 } else { r })
            .fold(0., f32::max);
        let inside_columns = cx + radius <= left && right <= cx + cw - radius;
        let inside_rows = cy + radius <= top && bottom <= cy + ch - radius;
        if !(inside_columns || inside_rows) {
            return false;
        }
    }
    instance.clip_params[0] = -1.;
    true
}

pub(crate) mod backdrop;
mod batch;
mod cache;
mod effects;
mod encode;
pub(crate) mod retained;

mod gpu_timer;
mod layer_atlas;
#[cfg(test)]
mod layer_cache_tests;
mod layer_content;
pub use gpu_timer::{ForegroundGpuTiming, GpuPassTotal, GpuStageSample};
mod device_pipelines;
mod layers;
mod render;
mod ring;
mod runs;
mod setup;
mod solid_span;
pub(crate) use device_pipelines::DevicePipelines;
mod surface;
mod text;

#[cfg(test)]
mod image_liveness_tests;
#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "linux", feature = "system-text"))]
mod atlas_tests;

#[cfg(all(test, target_os = "linux", feature = "system-text"))]
#[path = "damage_fallback_tests.rs"]
mod damage_fallback_tests;
