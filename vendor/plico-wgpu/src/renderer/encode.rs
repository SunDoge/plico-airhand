use super::backdrop::{
    BackdropSnapshot, GroupComposite, account_fixed_snapshot, capture_backdrop, draw_backdrop,
    effect_output_scissor,
};
use super::ring::intersect_scissor;
use super::*;

/// Bindings for the current color pass, invalidated whenever another encoder
/// path takes over. Like MyGO's drawBuilt, retain state between ordered runs.
#[derive(Default)]
pub(super) struct DrawPassState {
    pipeline: Option<*const wgpu::RenderPipeline>,
    texture: Option<*const wgpu::BindGroup>,
    mask: Option<*const wgpu::BindGroup>,
    scissor: Option<[u32; 4]>,
}

impl DrawPassState {
    fn bind(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        pipeline: &wgpu::RenderPipeline,
        texture: &wgpu::BindGroup,
        mask: &wgpu::BindGroup,
    ) {
        // Compare addresses of objects owned by the unchanged renderer/pass
        // scratch. The pointers are never dereferenced or kept across passes.
        let pipeline_id = std::ptr::from_ref(pipeline);
        let texture_id = std::ptr::from_ref(texture);
        let mask_id = std::ptr::from_ref(mask);
        if self.pipeline != Some(pipeline_id) {
            pass.set_pipeline(pipeline);
            self.pipeline = Some(pipeline_id);
        }
        if self.texture != Some(texture_id) {
            pass.set_bind_group(1, texture, &[]);
            self.texture = Some(texture_id);
        }
        if self.mask != Some(mask_id) {
            pass.set_bind_group(2, mask, &[]);
            self.mask = Some(mask_id);
        }
    }
}

// The render pass only consumes its clear color inside the replay regions.
// A panel covering every dirty pixel can replace the clear even when it
// covers only part of the window.
fn fold_backgrounds(
    items: DrawSource<'_>,
    areas: &[[u32; 4]],
    mut background: [f32; 4],
) -> (usize, [f32; 4]) {
    let mut count = 0;
    for item in items.iter() {
        let Some(color) = solid_background(item, areas) else {
            break;
        };
        count += 1;
        background = color;
    }
    (count, background)
}

fn solid_background(item: crate::Draw<'_>, areas: &[[u32; 4]]) -> Option<[f32; 4]> {
    let crate::Draw::Quad(quad) = item else {
        return None;
    };
    // Restrict replacement to pixel-aligned rectangles with exact RGBA8 colors.
    let covers = |[x, y, w, h]: [f32; 4]| {
        [x, y, w, h].iter().all(|v| v.fract() == 0.)
            && areas.iter().all(|&[left, top, width, height]| {
                x <= left as f32
                    && y <= top as f32
                    && x + w >= (left + width) as f32
                    && y + h >= (top + height) as f32
            })
    };
    let color = quad.colors[0];
    (!areas.is_empty()
        && matches!(quad.geometry, crate::QuadGeometry::AxisAligned)
        && covers(quad.rect)
        && quad.clip.is_none_or(covers)
        && quad.clip_contour.is_none()
        && quad.clip_radii == [0.; 4]
        && quad.radii == [0.; 4]
        && quad.shadow_sigma == 0.
        && quad.shadow_smoothing == 0.
        && quad.shadow_hole.is_none()
        && quad.border_width == 0.
        && !quad.material
        && color[3] == 1.
        && quad.colors[1] == color
        && color.iter().all(|channel| {
            let byte = f64::from(*channel) * 255.;
            (byte - byte.round()).abs() < 0.0001
        })
        && quad.validate().is_ok())
    .then_some(color)
}

fn combined_damage_scissor(scissors: &[InstanceScissor], areas: &[[u32; 4]]) -> Option<[u32; 4]> {
    if scissors.len() < 2 {
        return None;
    }
    let mut covered = 0_u8;
    for scissor in scissors {
        let InstanceScissor::InsideDamage(index) = *scissor else {
            return None;
        };
        covered |= 1 << index;
    }
    let mut minimum = [u32::MAX; 2];
    let mut maximum = [0; 2];
    while covered != 0 {
        let [left, top, width, height] = areas[covered.trailing_zeros() as usize];
        covered &= covered - 1;
        minimum[0] = minimum[0].min(left);
        minimum[1] = minimum[1].min(top);
        maximum[0] = maximum[0].max(left + width);
        maximum[1] = maximum[1].max(top + height);
    }
    Some([
        minimum[0],
        minimum[1],
        maximum[0] - minimum[0],
        maximum[1] - minimum[1],
    ])
}

impl Renderer {
    pub(super) fn specialized_quad_pipeline(
        &self,
        class: PipelineClass,
    ) -> Option<&wgpu::RenderPipeline> {
        let pipeline = class
            .slot()
            .and_then(|slot| self.pipelines.classes[slot].get());
        #[cfg(test)]
        let pipeline = pipeline.filter(|_| !self.class_pipelines_pending);
        pipeline
    }

    pub(crate) fn validate_frame(
        &self,
        item_count: usize,
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
    ) -> Result<()> {
        let limit = self.device.limits();
        let [width, height] = size;
        let pitch = u64::from(width).saturating_mul(4).div_ceil(256) * 256;
        if width == 0
            || height == 0
            || width > limit.max_texture_dimension_2d
            || height > limit.max_texture_dimension_2d
            || pitch.saturating_mul(u64::from(height)) > limit.max_buffer_size
            || item_count > 1_000_000
            || !time.is_finite()
            || !background
                .iter()
                .all(|v| v.is_finite() && (0. ..=1.).contains(v))
        {
            return Err(Error::InvalidInput {
                reason: "frame exceeds GPU limits or contains invalid size/time/color".into(),
            });
        }
        Ok(())
    }
    /// Draw in painter order and return tightly packed premultiplied RGBA8.
    /// Time is externally injected, in seconds; the renderer never reads a clock.
    pub fn render(
        &mut self,
        quads: &[Quad],
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
    ) -> Result<Vec<u8>> {
        let items: Vec<_> = quads.iter().map(crate::Draw::Quad).collect();
        self.render_items(&items, size, background, time)
    }
    pub(super) fn encode_frame(
        &mut self,
        items: &[crate::Draw<'_>],
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
    ) -> Result<wgpu::CommandEncoder> {
        self.scene_damage.invalidate();
        self.encode_frame_regions(DrawSource::Borrowed(items), size, background, time, None)
    }

    #[tracing::instrument(
        level = "debug",
        target = "plico::perf",
        name = "wgpu.encode",
        skip_all
    )]
    /// `regions` must be disjoint, as produced by SceneDamageTracker. None
    /// replays the full target; an empty set preserves all retained pixels.
    pub(crate) fn encode_frame_regions(
        &mut self,
        items: DrawSource<'_>,
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
        regions: Option<&[[u32; 4]]>,
    ) -> Result<wgpu::CommandEncoder> {
        if self.layer_depth == 0 {
            // Raw draws have no scene-level proof about their painter prefix.
            self.backdrop_read_keys.clear();
            self.backdrop_pool
                .prepare_frame(&self.backdrop_read_keys, &mut Vec::new());
            if let Some(gaussian) = &mut self.backdrop_gaussian {
                gaussian.prepare_frame(&self.backdrop_read_keys, None);
            }
        }
        self.encode_prepared_regions(items, size, background, time, regions, None)
    }

    pub(crate) fn encode_prepared_regions(
        &mut self,
        items: DrawSource<'_>,
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
        regions: Option<&[[u32; 4]]>,
        drawable: Option<crate::renderer::Drawable<'_>>,
    ) -> Result<wgpu::CommandEncoder> {
        self.batch_stats = FrameBatchStats::default();
        self.frame_budget = plico_renderer::FrameBudgetSample::default();
        if self.layer_depth == 0 {
            self.finish_layer_writes(false);
            self.frame_prefix_commands.clear();
            self.poll_gpu_budget();
            self.backdrop_pool.start_encoding();
            if let Some(gaussian) = &mut self.backdrop_gaussian {
                gaussian.start_encoding();
            }
            if let Some(compositor) = &mut self.backdrop_compositor {
                compositor.begin_frame();
            }
        }
        self.validate_frame(items.len(), size, background, time)?;
        let unchanged = regions.is_some_and(|r| r.is_empty())
            && self.target.as_ref().is_some_and(|t| t.size == size);
        let counters = (self.layer_allocations, self.layer_reuses);
        if !unchanged {
            let sources_unchanged = self.begin_image_frame(items);
            let texture_limit = self.layer_texture_limit();
            if let Some(height) = self
                .positioned_glyph_atlas
                .as_mut()
                .and_then(|atlas| atlas.begin_frame(texture_limit))
            {
                self.positioned_glyph_atlas = None;
                self.positioned_glyph_atlas_height = height;
            }
            if let Some(masks) = &mut self.path_masks {
                if masks.full || masks.unsubmitted {
                    self.path_masks = None;
                } else {
                    masks.begin_frame(sources_unchanged, |id| self.images.retains_source(id));
                }
            }
            self.prepare_effect_frame(items)?;
        }
        let result = self.encode_frame_at(items, size, background, time, regions, drawable);
        if result.is_ok()
            && let Some(masks) = &mut self.path_masks
        {
            let (copies, bytes) = masks.upload(&self.queue);
            self.images.uploads += copies;
            self.images.upload_bytes += bytes;
        }
        if result.is_ok()
            && let Some(glyphs) = &mut self.positioned_glyph_atlas
        {
            let (copies, bytes) = glyphs.upload(&self.queue);
            self.images.uploads += copies;
            self.images.upload_bytes += bytes;
        }
        if result.is_ok()
            && let Some(mips) = self.images.pending_mip_commands(&self.device)
        {
            // Image reductions must execute before child layers or the final
            // frame samples them. They remain one command buffer in the same
            // queue submission rather than creating a hidden cold-frame submit.
            self.frame_prefix_commands.push(mips);
        }
        if result.is_err() {
            self.finish_layer_writes(false);
            self.frame_prefix_commands.clear();
            self.instance_upload = None;
            self.cancel_gpu_budget();
        }
        // Encoded commands retain their own GPU references. Pass-local image
        // bindings, deferred layer scenes and effects must not keep evicted
        // textures/CPU raster payload alive until another frame or after trim.
        self.clear_frame_references();
        if !unchanged && result.is_ok() {
            self.images.finish_frame();
        }
        if !unchanged {
            if result.is_err() {
                self.effects = None;
            } else if let Some(effects) = &mut self.effects {
                effects.finish_frame(&self.queue);
            }
        }
        if self.layer_depth == 0 && (!unchanged || result.is_err()) {
            self.trim_idle_layers(items.layers().next().is_some());
        }
        if !unchanged {
            let mut bytes = 0u64;
            for (depth, context) in self.backdrop_contexts.iter_mut().enumerate() {
                if let Some(entry) = context {
                    let payload = u64::from(entry.size[0]) * u64::from(entry.size[1]) * 4;
                    if result.is_err()
                        || !self.context_charged.get(depth).copied().unwrap_or(false)
                        || bytes + payload > 64 * 1024 * 1024
                    {
                        *context = None;
                    } else {
                        bytes += payload;
                    }
                }
            }
        }
        if tracing::enabled!(target: "plico::perf", tracing::Level::TRACE) {
            let stats = self.layer_pool_stats();
            let effect_stats = self.effect_cache_stats();
            let positioned = self.positioned_glyph_cache_stats();
            let image_sources = self.image_cache_stats();
            let image_bindings = self.image_binding_stats();
            let target = self.target_storage_bytes();
            let rasters = self.raster_cache_stats();
            tracing::trace!(target:"plico::perf",target_color_bytes=target.0,readback_buffer_bytes=target.1,path_raster_bytes=rasters[0].1,svg_raster_bytes=rasters[1].1,clip_raster_bytes=rasters[2].1,layer_allocations=self.layer_allocations-counters.0,
                layer_reuses=self.layer_reuses-counters.1,layer_frame_bytes=self.frame_layer_bytes,
                layer_pool_entries=stats.entries,layer_pool_bytes=stats.retained_bytes,filter_allocations=stats.filter_allocations,filter_reuses=stats.filter_reuses,backdrop_pool_entries=stats.backdrop_entries,backdrop_pool_bytes=stats.backdrop_bytes,backdrop_allocations_total=stats.backdrop_allocations,backdrop_reuses_total=stats.backdrop_reuses,backdrop_uniform_entries=stats.backdrop_uniform_entries,backdrop_uniform_allocations_total=stats.backdrop_uniform_allocations,backdrop_uniform_reuses_total=stats.backdrop_uniform_reuses,backdrop_effect_uniform_entries=stats.backdrop_effect_uniform_entries,backdrop_effect_uniform_allocations_total=stats.backdrop_effect_uniform_allocations,backdrop_effect_uniform_reuses_total=stats.backdrop_effect_uniform_reuses,effect_targets=effect_stats.0,effect_bytes=effect_stats.1,effect_pipelines=effect_stats.2,positioned_fonts=positioned.0,positioned_source_bytes=positioned.1,positioned_rasters=positioned.2,positioned_raster_bytes=positioned.3,image_sources=image_sources.0,image_texture_bytes=image_sources.1,image_uploads_total=image_sources.2,image_source_hits_total=image_sources.3,image_bindings=image_bindings.0,image_binding_creations_total=image_bindings.1,scene_instances=self.batch_stats.instances,scene_draw_calls=self.batch_stats.draw_calls,occlusion_culled_draws=self.batch_stats.occlusion_culled_draws,ring_split_quads=self.batch_stats.ring_split_quads,analytic_clip_draws=self.batch_stats.analytic_clip_draws,plain_draw_calls=self.batch_stats.plain_draw_calls,fill_draw_calls=self.batch_stats.fill_draw_calls,shadow_draw_calls=self.batch_stats.shadow_draw_calls,glyph_draw_calls=self.batch_stats.glyph_draw_calls,color_glyph_draw_calls=self.batch_stats.color_glyph_draw_calls,image_draw_calls=self.batch_stats.image_draw_calls,scene_passes=self.batch_stats.passes,backdrop_textures=self.batch_stats.backdrop_textures,backdrop_shared_reads=self.batch_stats.backdrop_shared_reads,backdrop_effect_pixels=self.batch_stats.backdrop_effect_pixels,damage_clears=self.batch_stats.clears,"wgpu frame resources");
        }
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        if tracing::enabled!(target: "plico::perf", tracing::Level::TRACE) {
            let stats = self.paragraph_cache_stats();
            let atlas = self.text_stats();
            tracing::trace!(target: "plico::perf", paragraphs=stats.layouts,
                paragraph_rust_bytes=stats.rust_payload_bytes, paragraph_hits_total=stats.hits,
                paragraph_misses_total=stats.misses, paragraph_evictions_total=stats.evictions,
                application_fonts=stats.fonts, application_font_bytes=stats.font_bytes,
                atlas_cpu_bytes=atlas.atlas_cpu_bytes, atlas_gpu_bytes=atlas.atlas_gpu_bytes,
                glyph_upload_bytes_total=atlas.uploaded_bytes, "wgpu native text resources");
        }
        #[cfg(all(target_os = "windows", feature = "system-text"))]
        if tracing::enabled!(target: "plico::perf", tracing::Level::TRACE) {
            let stats = self.windows_text_cache_stats();
            tracing::trace!(target: "plico::perf", paragraphs=stats.layouts,
                paragraph_rust_bytes=stats.layout_bytes, rasters=stats.rasters,
                raster_payload_bytes=stats.raster_bytes, rasterizations_total=stats.rasterizations,
                colorizations_total=stats.colorizations, application_fonts=stats.font_files,
                native_font_copy_bytes=stats.font_copy_bytes, "wgpu DirectWrite resources");
        }
        #[cfg(all(target_os = "macos", feature = "system-text"))]
        if tracing::enabled!(target: "plico::perf", tracing::Level::TRACE) {
            let stats = self.macos_text_cache_stats();
            tracing::trace!(target: "plico::perf", paragraphs=stats.layouts, paragraph_rust_bytes=stats.layout_bytes,
                rasters=stats.rasters, raster_payload_bytes=stats.raster_bytes, rasterizations_total=stats.rasterizations,
                intrinsic_entries=stats.intrinsic_entries, intrinsic_bytes=stats.intrinsic_bytes,
                intrinsic_measurements_total=stats.intrinsic_measurements, "wgpu CoreText resources");
        }
        result
    }
    #[tracing::instrument(name="plico_wgpu.encode_frame",skip_all,fields(width=size[0],height=size[1],draws=items.len()))]
    pub(super) fn encode_frame_at(
        &mut self,
        items: DrawSource<'_>,
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
        regions: Option<&[[u32; 4]]>,
        drawable: Option<crate::renderer::Drawable<'_>>,
    ) -> Result<wgpu::CommandEncoder> {
        let mut encoder = self.device.create_command_encoder(&Default::default());
        self.begin_gpu_budget(&mut encoder);
        self.encode_frame_into(
            items,
            size,
            background,
            time,
            regions,
            drawable,
            [0.; 2],
            wgpu::TextureUsages::empty(),
            &mut encoder,
        )?;
        if let Some(staging) = &mut self.instance_upload {
            // The encoder owns the mapping callbacks, including when a
            // pending window frame is discarded before submission.
            staging.finish_and_recall_on_submit(&encoder);
        }
        Ok(encoder)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn encode_frame_into(
        &mut self,
        items: DrawSource<'_>,
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
        regions: Option<&[[u32; 4]]>,
        drawable: Option<crate::renderer::Drawable<'_>>,
        origin: [f32; 2],
        target_usage: wgpu::TextureUsages,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<()> {
        if self.layer_depth == 0 {
            self.frame_layer_bytes = 0;
            self.context_charged.fill(false);
        }
        self.validate_frame(items.len(), size, background, time)?;
        let [width, height] = size;
        // Only explicitly preserved images can load their own pixels.
        // Fresh drawables need the complement restored from the retained target.
        let regions = regions.filter(|r| match drawable {
            Some(Drawable {
                preserved: true, ..
            }) => true,
            _ => {
                (drawable.is_none() || r.len() == 1)
                    && self.target.as_ref().is_some_and(|t| t.size == size)
            }
        });
        let mut selected;
        let items = if let Some(regions) = regions.filter(|regions| !regions.is_empty()) {
            selected = std::mem::take(&mut self.pass_scratch.selected);
            items.select_damage(regions, &mut selected);
            DrawSource::Borrowed(selected.as_slice())
        } else {
            selected = Vec::new();
            items
        };
        if self.layer_depth == 0 {
            self.reserve_layer_rasters(if regions.is_some_and(|regions| regions.is_empty()) {
                DrawSource::Borrowed(&[])
            } else {
                items
            });
        }
        let (background_count, background) = if self.layer_depth == 0
            && self.inherited_backdrop.is_none()
            && self.source == crate::DEFAULT_MATERIAL
            && !self.force_general
        {
            fold_backgrounds(
                items,
                regions.unwrap_or(&[[0, 0, width, height]]),
                background,
            )
        } else {
            (0, background)
        };
        let prepare_started = Instant::now();
        let mut prepared = if regions.is_some_and(|r| r.is_empty()) {
            let mut instances = std::mem::take(&mut self.pass_scratch.instances);
            instances.clear();
            let mut scissors = std::mem::take(&mut self.pass_scratch.scissors);
            scissors.clear();
            PreparedInstances {
                instances,
                scissors,
            }
        } else {
            self.prepare_instances(
                items,
                size,
                origin,
                encoder,
                background_count,
                regions.is_some(),
            )?
        };
        if selected.capacity() != 0 {
            self.pass_scratch.recycle_selection(selected);
        }
        if let Some(regions) = regions {
            let mut write = 0;
            let mut span = None;
            let sweep = self.layer_depth == 0
                && origin == [0.; 2]
                && !self.force_no_occlusion_culling
                && regions.len() == 1;
            let combine = (2..=u8::BITS as usize).contains(&regions.len());
            for read in 0..prepared.instances.len() {
                let instance = prepared.instances[read];
                let mut scissor = prepared.scissors[read];
                let keep = if let Some(split) = scissor.bounds() {
                    regions
                        .iter()
                        .any(|&area| intersect_scissor(split, area).is_some())
                } else {
                    let [x, y, w, h] = instance.rect;
                    let [left, top, right, bottom] = [x - 1., y - 1., x + w + 1., y + h + 1.];
                    let first = regions.iter().enumerate().find(|&(_, &[rx, ry, rw, rh])| {
                        left < (rx + rw) as f32
                            && right > rx as f32
                            && top < (ry + rh) as f32
                            && bottom > ry as f32
                    });
                    if let Some((index, &[rx, ry, rw, rh])) = first
                        && combine
                        && instance.config[2] != 1.
                        // All AA pixels must fit the first intersecting region.
                        // A quad cut by any original scissor cannot fill a gap.
                        && left >= rx as f32
                        && top >= ry as f32
                        && right <= (rx + rw) as f32
                        && bottom <= (ry + rh) as f32
                    {
                        scissor = InstanceScissor::InsideDamage(index as u8);
                    }
                    first.is_some()
                };
                if keep
                    && (!sweep
                        || solid_span::SolidSpan::keep(&mut span, &instance, &mut scissor, size))
                {
                    prepared.instances[write] = instance;
                    prepared.scissors[write] = scissor;
                    write += 1;
                }
            }
            prepared.instances.truncate(write);
            prepared.scissors.truncate(write);
        } else if background_count > 0 && !self.force_no_occlusion_culling {
            solid_span::skip_clear_fills(&mut prepared, background);
        }
        let PreparedInstances {
            instances: mut instance_data,
            scissors,
        } = prepared;
        self.frame_budget.prepare_ms += prepare_started.elapsed().as_secs_f64() * 1e3;
        let instances = &instance_data;
        let backdrop_plan = self.plan_backdrops(
            instances,
            origin,
            size,
            !self.force_separate_backdrops
                && crate::mipmap::MipGenerator::supported(&self.device)
                && self.device.limits().max_texture_array_layers >= 16
                && self.device.limits().max_compute_workgroups_per_dimension
                    >= self
                        .device
                        .limits()
                        .max_texture_dimension_2d
                        .div_ceil(16)
                        .max(16),
        );
        let mut backdrop_snapshots: Vec<Vec<BackdropSnapshot>> =
            vec![Vec::new(); backdrop_plan.groups.len()];
        if instances
            .iter()
            .any(|instance| instance.config[2] == 4. && instance.config[1] == 1.)
        {
            self.ensure_plus_pipeline();
        }
        tracing::trace!(instances = instances.len(), "prepared ordered instances");
        let draw_count = instances.len();
        let restore = match (drawable, regions) {
            (
                Some(Drawable {
                    preserved: false, ..
                }),
                Some([dirty]),
            ) => Some(ring::outside_core([0, 0, width, height], *dirty)),
            _ => None,
        };
        let clear_regions = regions.filter(|_| restore.is_none()).unwrap_or_default();
        let upload_count = draw_count + clear_regions.len();
        if draw_count > 1_000_000
            || (upload_count.max(1).next_power_of_two() * std::mem::size_of::<Instance>()) as u64
                > self.device.limits().max_buffer_size
        {
            return Err(Error::InvalidInput {
                reason: "instance stream exceeds GPU limits".into(),
            });
        }
        let upload_started = Instant::now();
        // The retained target is RGBA8. Quantize both the load-op and
        // shader clear from the same values so replays cannot introduce a
        // one-byte seam when a channel falls on a quantization boundary.
        let clear = [
            background[0] * background[3],
            background[1] * background[3],
            background[2] * background[3],
            background[3],
        ]
        .map(|channel| ((f64::from(channel) * 255.).round_ties_even() / 255.) as f32);
        // Append integer-pixel clear quads to the existing upload. The scene
        // instancing and batch planner only see the preceding draw range.
        instance_data.extend(clear_regions.iter().map(|rect| Instance {
            rect: rect.map(|value| value as f32),
            color: clear,
            ..bytemuck::Zeroable::zeroed()
        }));
        let instances = &instance_data[..draw_count];
        let bytes = bytemuck::cast_slice(&instance_data);
        // Small root streams on unified memory can be sampled as vertices
        // directly. Isolated layers keep their separate upload lifetimes.
        const CHUNK_BYTES: u64 = 64 * 1024;
        let streamed = match wgpu::BufferSize::new(bytes.len() as u64) {
            Some(size)
                if self.layer_depth == 0
                    && size.get() <= CHUNK_BYTES
                    && self.info.backend == wgpu::Backend::Vulkan
                    && self.info.device_type == wgpu::DeviceType::IntegratedGpu
                    && self
                        .device
                        .features()
                        .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS) =>
            {
                let staging = self.instance_upload.get_or_insert_with(|| {
                    wgpu::util::StagingBelt::new_with_buffer_usages(
                        self.device.clone(),
                        CHUNK_BYTES,
                        wgpu::BufferUsages::VERTEX,
                    )
                });
                let slice = staging.allocate(
                    size,
                    const { wgpu::BufferSize::new(wgpu::MAP_ALIGNMENT).unwrap() },
                );
                slice
                    .get_mapped_range_mut()
                    .expect("mapped instance stream")
                    .copy_from_slice(bytes);
                let start = slice.offset();
                Some((slice.buffer().clone(), start..start + slice.size()))
            }
            Some(_) => {
                // Direct streams already supply their own vertex storage.
                if upload_count > self.capacity {
                    self.capacity = upload_count.next_power_of_two();
                    self.instances = Self::instance_buffer(&self.device, self.capacity);
                }
                self.queue.write_buffer(&self.instances, 0, bytes);
                None
            }
            None => None,
        };
        let frame_upload_bytes = self.frame.write(
            &self.queue,
            [
                width as f32,
                height as f32,
                time,
                1.,
                origin[0],
                origin[1],
                0.,
                0.,
            ],
        );
        self.frame_budget.upload_ms += upload_started.elapsed().as_secs_f64() * 1e3;
        self.frame_budget.upload_bytes +=
            (upload_count * std::mem::size_of::<Instance>()) as u64 + frame_upload_bytes;
        let view = if let Some(Drawable { view, .. }) = drawable {
            debug_assert!(self.layer_depth == 0);
            if restore.is_some() {
                self.prepare_present(wgpu::TextureFormat::Rgba8Unorm)?;
            }
            view.clone()
        } else {
            self.target(size, target_usage);
            self.target
                .as_ref()
                .expect("target just created")
                .view
                .clone()
        };
        let mut flush_draws: u64 = 0;
        let mut class_draws = [0_u64; PipelineClass::COUNT];
        let encode_started = Instant::now();
        let inherited_stamp = self
            .inherited_backdrop
            .is_some()
            .then(|| self.backdrop_gpu_stamp())
            .flatten();
        if let Some(base) = &self.inherited_backdrop {
            if let Some(stamp) = &inherited_stamp {
                stamp.begin(encoder);
            }
            base.seed(encoder, &view, origin);
            if let Some(stamp) = &inherited_stamp {
                stamp.end(encoder);
            }
        }
        self.batch_stats.instances += instances.len() as u64;
        let mut segment_start = 0;
        let mut pending_composite = None;
        loop {
            let marker = (segment_start..instances.len()).find(|&i| instances[i].color[3] == 3.);
            let segment_end = marker.unwrap_or(instances.len());
            self.batch_stats.passes += 1;
            if segment_start > 0 {
                self.batch_stats.group_color_resumes += 1;
            } else if self.layer_depth > 0 {
                self.batch_stats.layer_color_passes += 1;
            }
            {
                let color_stamp = self.color_gpu_stamp();
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Plico quad draw"),
                    timestamp_writes: color_stamp.as_ref().map(|stamp| stamp.render()),
                    color_attachments: &[Some(crate::pass::color_attachment(
                        &view,
                        if (regions.is_some() && restore.is_none())
                            || segment_start > 0
                            || self.inherited_backdrop.is_some()
                        {
                            wgpu::LoadOp::Load
                        } else {
                            wgpu::LoadOp::Clear(wgpu::Color {
                                r: f64::from(clear[0]),
                                g: f64::from(clear[1]),
                                b: f64::from(clear[2]),
                                a: f64::from(clear[3]),
                            })
                        },
                    ))],
                    ..Default::default()
                });
                if let Some(strips) = &restore
                    && segment_start == 0
                {
                    // Clear already supplied the dirty background. Restore the
                    // static pixels in this pass before binding the scene.
                    let src = &self.target.as_ref().expect("retained frame").view;
                    self.blitter
                        .as_mut()
                        .expect("prepared blitter")
                        .bind_source(&self.device, &mut pass, src);
                    for &[x, y, w, h] in strips.as_slice() {
                        pass.set_scissor_rect(x, y, w, h);
                        pass.draw(0..3, 0..1);
                        flush_draws += 1;
                    }
                }
                let full = [[0, 0, width, height]];
                let areas = regions.unwrap_or(&full);
                if let Some(group) = pending_composite.take() {
                    flush_draws +=
                        self.composite_backdrop_group(group, origin, size, areas, &mut pass);
                }
                pass.set_bind_group(0, &self.bind, &[]);
                pass.set_vertex_buffer(
                    0,
                    streamed.as_ref().map_or_else(
                        || self.instances.slice(..),
                        |(buffer, range)| buffer.slice(range.clone()),
                    ),
                );
                if !clear_regions.is_empty() && segment_start == 0 {
                    // One replacement draw clears all disjoint rectangles.
                    pass.set_pipeline(&self.pipelines.clear_pipeline);
                    pass.draw(0..6, draw_count as u32..upload_count as u32);
                    self.batch_stats.clears += clear_regions.len() as u64;
                    self.batch_stats.clear_draw_calls += 1;
                }
                // Like MyGO drawBuilt: bind each ordered batch once, then draw only
                // the disjoint damage rectangles it can actually reach. No sorting.
                let mut first = segment_start;
                // MyGO joinLast: small adjacent runs can share a call when
                // their bindings and blend state agree. Use the general
                // pipeline for mixed classes and keep specialized pipelines
                // for large runs, where the fragment cost matters.
                let mut pass_state = DrawPassState::default();
                let force_general = self.force_general;
                let mut pending: Option<super::runs::OrderedRun> = None;
                while first < segment_end {
                    let planned = super::runs::OrderedRun::plan(
                        instances,
                        &scissors,
                        first,
                        segment_end,
                        force_general,
                    );
                    let run = planned.draw;
                    let end = run.end;
                    if !pending
                        .as_mut()
                        .is_some_and(|previous| previous.try_join(&planned))
                    {
                        if let Some(previous) = pending.take() {
                            self.flush_run(
                                &mut pass,
                                previous.draw,
                                instances,
                                &scissors,
                                regions,
                                areas,
                                &mut pass_state,
                                [0, 0],
                                &mut flush_draws,
                                &mut class_draws,
                            );
                        }
                        if let Some(effect_index) = planned.backdrop {
                            let marker = instances[run.start];
                            let Some(output_scissor) = effect_output_scissor(marker, origin, size)
                            else {
                                first = end;
                                continue;
                            };
                            let mut scissors = areas
                                .iter()
                                .filter_map(|&area| intersect_scissor(output_scissor, area))
                                .peekable();
                            if scissors.peek().is_none() {
                                first = end;
                                continue;
                            }
                            let effect = self.pass_scratch.backdrops[effect_index].clone();
                            let (sampling, region, cache) =
                                self.backdrop_sampling(&effect, marker.rect, origin, size);
                            let plan = sampling.fixed_plan(
                                &self.device,
                                region,
                                self.force_generic_backdrop,
                            );
                            let levels = sampling.levels(region);
                            let member = backdrop_plan.member(run.start);
                            let cached = if let (Some(plan), Some(read), Some(gaussian)) =
                                (plan, cache, self.backdrop_gaussian.as_mut())
                                && read.unchanged_region == Some(region)
                            {
                                let snapshot =
                                    gaussian.reuse_snapshot(crate::backdrop_gaussian::Request {
                                        region,
                                        plan,
                                        key: Some((effect.id(), read.command)),
                                    });
                                if snapshot.is_some() {
                                    account_fixed_snapshot(&mut self.batch_stats, region, plan, 0);
                                }
                                snapshot
                            } else if plan.is_none() {
                                crate::backdrop_pool::SnapshotKey::from_read(
                                    effect.id(),
                                    cache,
                                    levels,
                                )
                                .and_then(|key| self.backdrop_pool.reuse_snapshot(key))
                                .map(|view| (view.clone(), view))
                            } else {
                                None
                            };
                            let shared = member.and_then(|(group, slot)| {
                                backdrop_snapshots[group].get(slot).cloned()
                            });
                            if member.is_some() {
                                self.batch_stats.backdrop_shared_reads += 1;
                            }
                            // Only a fresh read of the attachment requires a
                            // render-pass boundary. Ready snapshots are sampled
                            // in painter order inside the existing pass.
                            let snapshot = if let Some(snapshot) = cached.or(shared) {
                                snapshot
                            } else {
                                drop(pass);
                                let backdrop_stamp = self.backdrop_gpu_stamp();
                                if let Some(stamp) = &backdrop_stamp {
                                    stamp.begin(encoder);
                                }
                                let snapshot = if let Some((group, slot)) = member {
                                    let views = self.capture_backdrop_group(
                                        encoder,
                                        &backdrop_plan.groups[group],
                                    );
                                    let view = views[slot].clone();
                                    backdrop_snapshots[group] = views;
                                    view
                                } else {
                                    capture_backdrop(
                                        &self.device,
                                        &self.queue,
                                        &self.target.as_ref().unwrap().texture,
                                        &mut self.backdrop_prefilter,
                                        &mut self.backdrop_gaussian,
                                        &mut self.backdrop_pool,
                                        &mut self.batch_stats,
                                        encoder,
                                        &effect,
                                        region,
                                        plan,
                                        levels,
                                        cache,
                                    )
                                };
                                if let Some(stamp) = &backdrop_stamp {
                                    stamp.end(encoder);
                                }
                                let color_stamp = self.color_gpu_stamp();
                                pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                    label: Some("Plico quad draw (continued)"),
                                    timestamp_writes: color_stamp
                                        .as_ref()
                                        .map(|stamp| stamp.render()),
                                    color_attachments: &[Some(crate::pass::color_attachment(
                                        &view,
                                        wgpu::LoadOp::Load,
                                    ))],
                                    ..Default::default()
                                });
                                pass.set_vertex_buffer(
                                    0,
                                    streamed.as_ref().map_or_else(
                                        || self.instances.slice(..),
                                        |(buffer, range)| buffer.slice(range.clone()),
                                    ),
                                );
                                self.batch_stats.passes += 1;
                                self.batch_stats.backdrop_color_resumes += 1;
                                snapshot
                            };
                            let draw_stamp = self.root_backdrop_draw_stamp();
                            if let Some(stamp) = &draw_stamp {
                                stamp.write_draw_boundary(&mut pass, false);
                            }
                            self.batch_stats.backdrop_effect_pixels += draw_backdrop(
                                &mut self.effects,
                                &self.device,
                                &mut pass,
                                &effect,
                                &snapshot,
                                region,
                                plan.is_some(),
                                &self.atlas_texture.layout,
                                run.mask.binding(
                                    &self.atlas_texture.bind,
                                    self.path_masks.as_ref(),
                                    &self.pass_scratch.images,
                                ),
                                marker,
                                origin,
                                scissors,
                            );
                            if let Some(stamp) = &draw_stamp {
                                stamp.write_draw_boundary(&mut pass, true);
                            }
                            pass.set_bind_group(0, &self.bind, &[]);
                            pass_state = DrawPassState::default();
                            first = end;
                            continue;
                        }
                        pending = Some(planned);
                    }
                    first = end;
                }
                if let Some(previous) = pending.take() {
                    self.flush_run(
                        &mut pass,
                        previous.draw,
                        instances,
                        &scissors,
                        regions,
                        areas,
                        &mut pass_state,
                        [0, 0],
                        &mut flush_draws,
                        &mut class_draws,
                    );
                }
            }
            let Some(marker) = marker else {
                break;
            };
            let layer =
                self.pass_scratch.deferred_layers[instances[marker].config[3] as usize].clone();
            let input = layer.backdrop_context_bounds();
            let capture_stamp = self.backdrop_gpu_stamp();
            if let Some(stamp) = &capture_stamp {
                stamp.begin(encoder);
            }
            let context = self.capture_backdrop_context(encoder, origin, size, input)?;
            if let Some(stamp) = &capture_stamp {
                stamp.end(encoder);
            }

            let resource = self.render_layer(&layer, Some(context.clone()), encoder, None)?;
            // The next parent pass composites this child before any
            // sibling can read or draw over its contribution.
            pending_composite = Some(GroupComposite {
                output: resource.view,
                backdrop: context.view,
                backdrop_origin: context.origin,
                marker: instances[marker],
                alpha: layer.alpha,
            });
            segment_start = marker + 1;
        }
        self.batch_stats.draw_calls += flush_draws;
        self.batch_stats.record_classes(&class_draws);
        self.frame_budget.instances += instances.len() as u64;
        self.frame_budget.draw_calls += flush_draws;
        self.frame_budget.encode_ms += encode_started.elapsed().as_secs_f64() * 1e3;
        if self.layer_depth == 0 {
            self.frame_budget.passes = self.batch_stats.passes;
            self.frame_budget.layer_bytes = self.frame_layer_bytes;
            self.frame_budget.foreground_filter_pixels = self.batch_stats.foreground_filter_pixels;
            self.frame_budget.foreground_filter_samples =
                self.batch_stats.foreground_filter_samples;
            self.frame_budget.effect_bytes = self.frame_effect_bytes;
            self.frame_budget.backdrop_copies = self.batch_stats.backdrop_copies;
            self.frame_budget.backdrop_filter_pixels = self.batch_stats.backdrop_filter_pixels;
            self.frame_budget.backdrop_mip_passes = self.batch_stats.backdrop_mip_passes;
            self.frame_budget.backdrop_bytes = self.batch_stats.backdrop_bytes;
            self.frame_budget.backdrop_textures = self.batch_stats.backdrop_textures;
            self.frame_budget.backdrop_shared_reads = self.batch_stats.backdrop_shared_reads;
            self.frame_budget.backdrop_effect_pixels = self.batch_stats.backdrop_effect_pixels;
        }
        // Keep this frame's grown capacity for the next frame's staging vector.
        // Error paths drop the buffer instead; the next frame simply reallocates.
        self.pass_scratch.instances = instance_data;
        self.pass_scratch.scissors = scissors;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn flush_run(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        run: RunFlush,
        instances: &[Instance],
        scissors: &[InstanceScissor],
        regions: Option<&[[u32; 4]]>,
        areas: &[[u32; 4]],
        pass_state: &mut DrawPassState,
        viewport_origin: [u32; 2],
        draw_calls: &mut u64,
        class_draws: &mut [u64; PipelineClass::COUNT],
    ) {
        // Resolve every self borrow before the pass ops so the caller's
        // encoder/pass lifetimes stay disjoint from self.
        let run_instances = &instances[run.start..run.end];
        let combined = regions
            .filter(|_| run.scissor.is_none())
            .and_then(|areas| combined_damage_scissor(&scissors[run.start..run.end], areas));
        let bounds = regions.filter(|_| combined.is_none()).and_then(|_| {
            run_instances.iter().try_fold(
                [
                    f32::INFINITY,
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    f32::NEG_INFINITY,
                ],
                |mut bounds, instance| {
                    if instance.config[2] == 1. {
                        return None;
                    }
                    let [x, y, w, h] = instance.rect;
                    bounds[0] = bounds[0].min(x - 1.);
                    bounds[1] = bounds[1].min(y - 1.);
                    bounds[2] = bounds[2].max(x + w + 1.);
                    bounds[3] = bounds[3].max(y + h + 1.);
                    Some(bounds)
                },
            )
        });
        let (pipeline, specialized) = if matches!(run.texture, RunTexture::Video(_)) {
            (&self.pipelines.video(&self.device).pipeline, false)
        } else if run.erase {
            (
                self.erase_pipeline
                    .as_ref()
                    .expect("erase pipeline prepared"),
                false,
            )
        } else if run.plus {
            (
                self.plus_pipeline.as_ref().expect("plus pipeline prepared")
                    as &wgpu::RenderPipeline,
                false,
            )
        } else {
            let specialized = self.specialized_quad_pipeline(run.class);
            (specialized.unwrap_or(&self.pipeline), specialized.is_some())
        };
        let atlas_bind = &self.atlas_texture.bind;
        let texture_bind = match run.texture {
            RunTexture::Image(slot) | RunTexture::Video(slot) => {
                &self.pass_scratch.images[slot].bind
            }
            RunTexture::Unused | RunTexture::Atlas => atlas_bind,
        };
        let mask_bind = run.mask.binding(
            atlas_bind,
            self.path_masks.as_ref(),
            &self.pass_scratch.images,
        );
        let mut bound = false;
        let areas = combined.as_ref().map_or(areas, std::slice::from_ref);
        // The middle and ends are disjoint, so replace the middle first
        // and leave the analytic shader in charge of the original edges.
        let strips;
        let areas = if specialized
            && matches!(run.class, PipelineClass::Contour)
            && !self.force_no_ring_splitting
            && self.layer_depth == 0
            && regions.is_some()
            && viewport_origin == [0, 0]
            && run.scissor.is_none()
            && let Some(slot) = run.class.slot()
            && let [area] = areas
            && let [panel] = run_instances
            && let Some(split) = ring::opaque_panel(panel, *area)
        {
            let [x, y, w, h] = split.core;
            pass.set_pipeline(&self.pipelines.clear_pipeline);
            pass.set_scissor_rect(x, y, w, h);
            pass.draw(0..6, run.start as u32..run.end as u32);
            *pass_state = DrawPassState::default();
            *draw_calls += 1;
            class_draws[slot] += 1;
            strips = split;
            strips.as_slice()
        } else {
            areas
        };
        for &area in areas {
            let Some([x, y, w, h]) = run
                .scissor
                .map_or(Some(area), |split| intersect_scissor(split, area))
            else {
                continue;
            };
            if bounds.is_some_and(|[left, top, right, bottom]| {
                right <= x as f32
                    || bottom <= y as f32
                    || left >= (x + w) as f32
                    || top >= (y + h) as f32
            }) {
                continue;
            }
            if !bound {
                pass_state.bind(pass, pipeline, texture_bind, mask_bind);
                bound = true;
            }
            let [x, y] = [x + viewport_origin[0], y + viewport_origin[1]];
            if pass_state.scissor != Some([x, y, w, h]) {
                pass.set_scissor_rect(x, y, w, h);
                pass_state.scissor = Some([x, y, w, h]);
            }
            pass.draw(0..run.vertex_count, run.start as u32..run.end as u32);
            *draw_calls += 1;
            if specialized && let Some(slot) = run.class.slot() {
                class_draws[slot] += 1;
            }
        }
    }
}

#[test]
fn background_folding_stops_at_the_first_non_replacement() {
    let full = Quad::new([0., 0., 32., 64.], [1.; 4]);
    let mut translucent = full;
    translucent.colors = [[0., 0., 0., 0.5]; 2];
    let mut clipped = full;
    clipped.clip = Some([0., 0., 32., 63.5]);
    let mut rounded = full;
    rounded.radii = [4.; 4];
    for barrier in [translucent, clipped, rounded] {
        let draws = [
            crate::Draw::Quad(&full),
            crate::Draw::Quad(&barrier),
            crate::Draw::Quad(&full),
        ];
        assert_eq!(
            fold_backgrounds(DrawSource::Borrowed(&draws), &[[0, 0, 32, 64]], [0.; 4]),
            (1, [1.; 4])
        );
    }
}

#[test]
fn panel_clear_requires_every_damage_rect_inside_both_panel_and_clip() {
    let mut panel = Quad::new([4., 8., 80., 24.], [1.; 4]);
    panel.clip = Some([8., 0., 80., 24.]);
    let areas = [[8, 8, 10, 10], [76, 16, 8, 8]];
    let color =
        |panel: &Quad, areas: &[[u32; 4]]| solid_background(crate::Draw::Quad(panel), areas);
    assert_eq!(color(&panel, &areas), Some([1.; 4]));
    assert_eq!(color(&panel, &[]), None);
    for outside in [[7, 8, 10, 10], [76, 16, 9, 8], [76, 16, 8, 9]] {
        assert_eq!(color(&panel, &[areas[0], outside]), None);
    }
    panel.clip = Some([8.25, 0., 80., 24.]);
    assert_eq!(color(&panel, &areas), None);
}
