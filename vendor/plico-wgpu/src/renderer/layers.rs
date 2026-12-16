use super::*;
use crate::bindings;
use plico_renderer::filter::{BlurEdge, GaussianBlur};
use std::rc::{Rc, Weak};

type FilterKey = (u32, BlurEdge, Option<[u32; 4]>);

const PHASE_HISTORY_FRAMES: u64 = 3;
// Only optional phase retention uses this ceiling. The frame's required
// textures remain subject to the ordinary layer budget.
const PHASE_HISTORY_POOL_BYTES: u64 = 16 * 1024 * 1024;
const LAYER_SWEEP_INTERVAL: u64 = 120;
const LAYER_IDLE_FRAMES: u64 = 240;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct LayerRasterKey {
    scene: *const crate::scene::PreparedScene,
    rect: [u32; 4],
    filter: Option<(u32, u32, Option<[u32; 4]>)>,
}

impl LayerRasterKey {
    fn new(
        scene: *const crate::scene::PreparedScene,
        rect: [f32; 4],
        filter: Option<FilterKey>,
    ) -> Self {
        Self {
            scene,
            rect: rect.map(|value| if value == 0. { 0 } else { value.to_bits() }),
            filter: filter.map(|(sigma, edge, ink)| (sigma, edge as u32, ink)),
        }
    }

    pub(super) fn for_layer(
        layer: &crate::scene::PreparedLayer,
        filter: Option<FilterKey>,
    ) -> Self {
        Self::new(Rc::as_ptr(&layer.scene), layer.quad.rect, filter)
    }
}

/// The prepared scene is the version of the pixels. Keep only a weak reference
/// so the texture pool cannot extend the lifetime of paint sources.
#[derive(Clone)]
pub(super) struct LayerVersion {
    scene: Weak<crate::scene::PreparedScene>,
    rect: [f32; 4],
    filter: Option<FilterKey>,
}

pub(super) struct LayerContents {
    version: LayerVersion,
    pub(super) local: Option<Box<super::layer_content::Content>>,
    submitted: bool,
}

impl LayerVersion {
    pub(super) fn is_live(&self) -> bool {
        self.scene.strong_count() != 0
    }

    fn filter_key(
        layer: &crate::scene::PreparedLayer,
        blur: Option<GaussianBlur>,
    ) -> Option<FilterKey> {
        blur.map(|blur| (blur.sigma.to_bits(), blur.edge, layer.source_ink))
    }

    pub(super) fn new(layer: &crate::scene::PreparedLayer, filter: Option<FilterKey>) -> Self {
        Self {
            scene: Rc::downgrade(&layer.scene),
            rect: layer.quad.rect,
            filter,
        }
    }

    pub(super) fn matches(
        &self,
        layer: &crate::scene::PreparedLayer,
        filter: Option<FilterKey>,
    ) -> bool {
        self.scene.as_ptr() == Rc::as_ptr(&layer.scene)
            && self.rect == layer.quad.rect
            && self.filter == filter
    }

    pub(super) fn key(&self) -> LayerRasterKey {
        LayerRasterKey::new(self.scene.as_ptr(), self.rect, self.filter)
    }
}

impl LayerTarget {
    fn submitted_raster(&self, filtered: bool) -> LayerRaster {
        if filtered {
            let (workspace, image) = self.blur.as_ref().expect("submitted filtered raster");
            LayerRaster {
                image: image.clone(),
                view: workspace.output_view().clone(),
            }
        } else {
            LayerRaster {
                image: self.image.clone(),
                view: self.target.view.clone(),
            }
        }
    }
}

impl Renderer {
    /// A texture selected for drawing must survive earlier allocations.
    /// Index only submitted snapshots before encoding any child layer.
    pub(super) fn reserve_layer_rasters(&mut self, items: DrawSource<'_>) {
        self.layer_raster_frame = self.layer_raster_frame.wrapping_add(1);
        self.frame_layer_rasters.clear();
        self.frame_layer_content.clear();
        self.layer_used.clear();
        self.layer_used.resize(self.layer_pool.len(), false);
        if items.layers().next().is_none() {
            return;
        }
        #[cfg(test)]
        if self.force_layer_repaint {
            return;
        }
        for (slot, entry) in self.layer_pool.iter().enumerate() {
            if let Some(contents) = entry.as_ref().and_then(|entry| entry.contents.as_ref())
                && contents.submitted
            {
                if contents.version.is_live() {
                    self.frame_layer_rasters
                        .entry(contents.version.key())
                        .or_insert(slot);
                }
                if let Some(local) = &contents.local {
                    self.frame_layer_content.entry(local.hash).or_insert(slot);
                }
            }
        }
        if !self.frame_layer_rasters.is_empty() || !self.frame_layer_content.is_empty() {
            self.mark_referenced_layer_rasters(items);
        }
    }

    fn mark_referenced_layer_rasters(&mut self, items: DrawSource<'_>) {
        for (_, layer) in items.layers() {
            let filter = LayerVersion::filter_key(layer, layer.raster_filter());
            let key = LayerRasterKey::for_layer(layer, filter);
            if let Some(&slot) = self.frame_layer_rasters.get(&key) {
                self.layer_used[slot] = true;
            } else if filter.is_none()
                && !self.frame_layer_content.is_empty()
                && layer.scene.reusable_raster()
                && self.layer_content_scratch.update(layer).is_some()
                && let Some(&slot) = self
                    .frame_layer_content
                    .get(&self.layer_content_scratch.hash)
                && self.layer_pool[slot]
                    .as_ref()
                    .and_then(|entry| entry.contents.as_ref())
                    .and_then(|contents| contents.local.as_deref())
                    == Some(&self.layer_content_scratch)
            {
                // Reserve the translated match before any sibling can
                // overwrite this target. Its submitted version is unchanged.
                self.frame_layer_rasters.insert(key, slot);
                self.layer_used[slot] = true;
            } else {
                self.mark_referenced_layer_rasters(DrawSource::Prepared(&layer.scene));
            }
        }
    }

    pub(super) fn submitted_layer_raster_slot(
        &self,
        layer: &crate::scene::PreparedLayer,
        filter: Option<GaussianBlur>,
    ) -> Option<usize> {
        if !layer.scene.reusable_raster() {
            return None;
        }
        #[cfg(test)]
        if self.force_layer_repaint {
            return None;
        }
        let key = LayerVersion::filter_key(layer, filter);
        let &slot = self
            .frame_layer_rasters
            .get(&LayerRasterKey::for_layer(layer, key))?;
        // Reservation validated any translated match and kept the slot live.
        let contents = self.layer_pool.get(slot)?.as_ref()?.contents.as_ref()?;
        contents.submitted.then_some(slot)
    }

    pub(super) fn reuse_layer_raster(
        &mut self,
        layer: &crate::scene::PreparedLayer,
        filter: Option<GaussianBlur>,
    ) -> Option<LayerRaster> {
        let slot = self.submitted_layer_raster_slot(layer, filter)?;
        let entry = self.layer_pool[slot].as_mut()?;
        // Keep this target available for every sample recorded in this frame.
        entry.last_used_frame = self.layer_raster_frame;
        self.layer_used[slot] = true;
        self.layer_reuses += 1;
        Some(entry.submitted_raster(filter.is_some()))
    }

    pub(super) fn finish_layer_writes(&mut self, submitted: bool) {
        if let Some(atlas) = &mut self.layer_atlas {
            atlas.finish_writes(submitted);
        }
        for slot in self.pending_layer_writes.drain(..) {
            if let Some(Some(entry)) = self.layer_pool.get_mut(slot) {
                if submitted {
                    if let Some(contents) = &mut entry.contents {
                        contents.submitted = true;
                    }
                } else {
                    entry.contents = None;
                }
            }
        }
    }

    pub(crate) fn layer_texture_limit(&self) -> u32 {
        self.device.limits().max_texture_dimension_2d
    }

    pub(super) fn new_layer_frame(&self) -> (FrameUniform, wgpu::BindGroup) {
        let frame = FrameUniform::new(&self.device, "Plico layer frame");
        let bind = bindings::group(
            &self.device,
            Some("Plico layer frame bind"),
            &self.pipelines.frame_layout,
            [frame.buffer.as_entire_binding()],
        );
        (frame, bind)
    }

    pub(super) fn new_layer_buffers(&self) -> LayerBuffers {
        let (frame, bind) = self.new_layer_frame();
        LayerBuffers {
            frame,
            bind,
            instances: Self::instance_buffer(&self.device, INITIAL_INSTANCE_CAPACITY),
            capacity: INITIAL_INSTANCE_CAPACITY,
        }
    }

    /// Intermediate color-texture pixel payload requested by isolated layers
    /// in the most recently encoded frame (excluding driver overhead/in-flight frames).
    pub fn layer_frame_bytes(&self) -> u64 {
        self.frame_layer_bytes
    }
    pub fn layer_pool_stats(&self) -> LayerPoolStats {
        let mut stats = LayerPoolStats {
            allocations: self.layer_allocations,
            reuses: self.layer_reuses,
            filter_allocations: self.filter_allocations,
            filter_reuses: self.filter_reuses,
            ..Default::default()
        };
        if let Some(atlas) = &self.layer_atlas {
            stats.entries += 1;
            stats.retained_bytes += atlas.bytes();
        }
        for entry in self.layer_pool.iter().flatten() {
            stats.entries += 1;
            stats.retained_bytes += entry.bytes();
        }
        for context in self.backdrop_contexts.iter().flatten() {
            stats.backdrop_context_entries += 1;
            stats.backdrop_context_bytes +=
                u64::from(context.size[0]) * u64::from(context.size[1]) * 4;
        }
        let (entries, bytes, allocations, reuses) = self.backdrop_pool.stats();
        stats.backdrop_entries = entries;
        stats.backdrop_bytes = bytes;
        stats.backdrop_allocations = allocations;
        stats.backdrop_reuses = reuses;
        if let Some(gaussian) = &self.backdrop_gaussian {
            let (entries, bytes, allocations, reuses) = gaussian.stats();
            stats.backdrop_entries += entries;
            stats.backdrop_bytes += bytes;
            stats.backdrop_allocations += allocations;
            stats.backdrop_reuses += reuses;
        }
        if let Some(compositor) = &self.backdrop_compositor {
            let (entries, allocations, reuses) = compositor.uniform_stats();
            stats.backdrop_uniform_entries = entries;
            stats.backdrop_uniform_allocations = allocations;
            stats.backdrop_uniform_reuses = reuses;
        }
        if let Some(effects) = &self.effects {
            let (entries, allocations, reuses) = effects.direct_uniform_stats();
            stats.backdrop_effect_uniform_entries = entries;
            stats.backdrop_effect_uniform_allocations = allocations;
            stats.backdrop_effect_uniform_reuses = reuses;
        }
        stats
    }
    /// Release idle intermediate targets without invalidating retained final pixels.
    pub fn trim_layer_pool(&mut self) {
        self.backdrop_contexts.clear();
        self.context_charged.clear();
        self.backdrop_pool.clear();
        if let Some(effects) = &mut self.effects {
            effects.clear_direct_backdrop_bindings();
        }
        if let Some(gaussian) = &mut self.backdrop_gaussian {
            gaussian.clear();
        }
        if let Some(compositor) = &mut self.backdrop_compositor {
            compositor.clear_uniforms();
        }
        self.layer_atlas = None;
        self.pending_layer_writes.clear();
        self.layer_pool.clear();
        self.frame_layer_rasters.clear();
        self.frame_layer_content.clear();
        self.layer_content_scratch = Default::default();
        self.layer_used.clear();
        self.clear_frame_images();
    }
    pub(super) fn trim_idle_layers(&mut self, keep: bool) {
        if !keep {
            self.layer_atlas = None;
            self.pending_layer_writes.clear();
            self.layer_pool.clear();
            self.frame_layer_rasters.clear();
            self.frame_layer_content.clear();
            self.layer_used.clear();
            return;
        }
        if self.layer_raster_frame.is_multiple_of(LAYER_SWEEP_INTERVAL) {
            if self.layer_atlas.as_ref().is_some_and(|atlas| {
                self.layer_raster_frame.wrapping_sub(atlas.last_used_frame) > LAYER_IDLE_FRAMES
            }) {
                self.layer_atlas = None;
            }
            for (slot, entry) in self.layer_pool.iter_mut().enumerate() {
                if !self.layer_used[slot]
                    && entry.as_ref().is_some_and(|target| {
                        self.layer_raster_frame.wrapping_sub(target.last_used_frame)
                            > LAYER_IDLE_FRAMES
                    })
                {
                    *entry = None;
                }
            }
        }
        let mut stats = self.layer_pool_stats();
        while stats.retained_bytes > 128 * 1024 * 1024 || stats.entries > 128 {
            let candidate = self
                .layer_pool
                .iter()
                .enumerate()
                .filter_map(|(slot, entry)| {
                    let target = entry.as_ref()?;
                    let age = self.layer_raster_frame.wrapping_sub(target.last_used_frame);
                    Some((!self.layer_used[slot], age, slot))
                })
                .max();
            let Some((_, _, index)) = candidate else {
                break;
            };
            let entry = self.layer_pool[index].take().unwrap();
            stats.retained_bytes -= entry.bytes();
            stats.entries -= 1;
        }
        while self.layer_pool.last().is_some_and(|entry| entry.is_none()) {
            self.layer_pool.pop();
        }
    }
    pub(super) fn capture_backdrop_context(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        origin: [f32; 2],
        size: [u32; 2],
        input: kurbo::Rect,
    ) -> Result<crate::backdrop_context::Context> {
        let input = input.expand().intersect(kurbo::Rect::new(
            origin[0] as f64,
            origin[1] as f64,
            origin[0] as f64 + size[0] as f64,
            origin[1] as f64 + size[1] as f64,
        ));
        let source_offset = wgpu::Origin3d {
            x: (input.x0 - origin[0] as f64).max(0.) as u32,
            y: (input.y0 - origin[1] as f64).max(0.) as u32,
            z: 0,
        };
        let origin = [input.x0 as f32, input.y0 as f32];
        let size = [
            (input.width() as u32).max(1),
            (input.height() as u32).max(1),
        ];
        let depth = self.layer_depth as usize;
        self.backdrop_contexts
            .resize_with(self.backdrop_contexts.len().max(depth + 1), || None);
        self.context_charged
            .resize(self.context_charged.len().max(depth + 1), false);
        let replace = self.backdrop_contexts[depth]
            .as_ref()
            .is_none_or(|context| context.size != size);
        if replace || !self.context_charged[depth] {
            let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
            if self.frame_layer_bytes + bytes > 128 * 1024 * 1024 {
                return Err(Error::InvalidInput {
                    reason: "group backdrop context exceeds 128 MiB frame budget".into(),
                });
            }
            self.frame_layer_bytes += bytes;
            self.context_charged[depth] = true;
        }
        if replace {
            self.backdrop_contexts[depth] = Some(crate::backdrop_context::Context::new(
                &self.device,
                size,
                origin,
            ));
        }
        let mut output = self.backdrop_contexts[depth].as_ref().unwrap().clone();
        output.origin = origin;
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                origin: source_offset,
                ..self.target.as_ref().unwrap().texture.as_image_copy()
            },
            output.texture.as_image_copy(),
            crate::texture::extent_2d([size[0], size[1]]),
        );

        Ok(output)
    }

    pub(super) fn render_layer(
        &mut self,
        layer: &crate::scene::PreparedLayer,
        inherited: Option<crate::backdrop_context::Context>,
        encoder: &mut wgpu::CommandEncoder,
        filters: Option<&mut Vec<crate::blur::ComputeJob>>,
    ) -> Result<LayerRaster> {
        let [x, y, width, height] = layer.quad.rect;
        let size = [width as u32, height as u32];
        let _span = tracing::trace_span!(
            "plico_wgpu.isolated_layer",
            width = size[0],
            height = size[1]
        )
        .entered();
        let raster_filter = layer.raster_filter();
        let filter_key = LayerVersion::filter_key(layer, raster_filter);
        let reusable = inherited.is_none() && layer.scene.reusable_raster();
        #[cfg(test)]
        let reusable = reusable && !self.force_layer_repaint;
        let in_place = self.in_place_foreground_blur;
        let planes = if raster_filter.is_none() {
            1
        } else if in_place {
            2
        } else {
            3
        };
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4 * planes;
        if self.layer_depth >= 16 {
            return Err(Error::InvalidInput {
                reason: format!(
                    "isolated layer depth {} exceeds limit 16 ({}x{} target)",
                    self.layer_depth + 1,
                    size[0],
                    size[1]
                ),
            });
        }
        if inherited.is_none()
            && let Some(raster) = self.reuse_layer_raster(layer, raster_filter)
        {
            return Ok(raster);
        }
        if self.frame_layer_bytes + bytes > 128 * 1024 * 1024 {
            return Err(Error::InvalidInput {
                reason: format!(
                    "isolated layers exceed 128 MiB frame budget: {} bytes used, {} requested for {}x{} at depth {}",
                    self.frame_layer_bytes,
                    bytes,
                    size[0],
                    size[1],
                    self.layer_depth + 1
                ),
            });
        }
        self.frame_layer_bytes += bytes;
        self.layer_depth += 1;
        // A texture used earlier in this frame may still be sampled by its
        // parent. Only entries from prior frames are eligible for reuse.
        let target_usage = if in_place
            && raster_filter.is_some()
            && crate::mipmap::MipGenerator::supported(&self.device)
        {
            wgpu::TextureUsages::STORAGE_BINDING
        } else {
            wgpu::TextureUsages::empty()
        };
        let fractional = layer
            .quad
            .clip
            .is_some_and(|rect| rect[0].fract() != 0. || rect[1].fract() != 0.);
        let slot = self
            .available_layer_slot(
                size,
                target_usage,
                reusable && filter_key.is_none() && fractional,
            )
            .unwrap_or_else(|| {
                self.layer_pool.push(None);
                self.layer_used.push(false);
                self.layer_pool.len() - 1
            });
        self.layer_used[slot] = true;
        let saved = self.layer_pool[slot].take();
        let parent_target = self.target.take();
        let (cached_image, mut workspace, child_buffers) = if let Some(entry) = saved {
            self.target = Some(entry.target);
            (Some(entry.image), entry.blur, entry.buffers)
        } else {
            (None, None, self.new_layer_buffers())
        };
        // Each child target owns its instance and frame buffers. This lets the
        // parent's already-recorded commands and the child commands coexist in
        // one queue submission without later write_buffer calls changing what
        // an earlier command buffer observes.
        let parent_buffers = LayerBuffers {
            frame: std::mem::replace(&mut self.frame, child_buffers.frame),
            bind: std::mem::replace(&mut self.bind, child_buffers.bind),
            instances: std::mem::replace(&mut self.instances, child_buffers.instances),
            capacity: std::mem::replace(&mut self.capacity, child_buffers.capacity),
        };
        // Keep the parent's tables paired with its in-progress draw indices,
        // and reuse one fully released scratch slot per nested depth.
        let depth = usize::from(self.layer_depth);
        self.layer_pass_scratch.resize_with(
            self.layer_pass_scratch.len().max(depth),
            PassScratch::default,
        );
        let child = std::mem::take(&mut self.layer_pass_scratch[depth - 1]);
        let parent_scratch = std::mem::replace(&mut self.pass_scratch, child);
        let parent_context = std::mem::replace(&mut self.inherited_backdrop, inherited);
        let encoded = self.encode_frame_into(
            DrawSource::Prepared(&layer.scene),
            size,
            [0.; 4],
            0.,
            None,
            None,
            [x, y],
            target_usage,
            encoder,
        );
        let mut resource = cached_image;
        let result = encoded.map(|()| {
            let image = if let Some(image) = &resource {
                self.layer_reuses += 1;
                image.clone()
            } else {
                self.layer_allocations += 1;
                let image = crate::image::GpuImage::from_view(
                    &self.device,
                    &self.atlas_texture.layout,
                    &self.target.as_ref().expect("encoded layer target").view,
                );
                resource = Some(image.clone());
                image
            };
            let (image, view) = if let Some(blur) = raster_filter {
                let pipeline = self
                    .blur
                    .get_or_insert_with(|| crate::blur::Blur::new(&self.device));
                if workspace.is_none() {
                    let target = &self.target.as_ref().unwrap().texture;
                    workspace = Some(if in_place {
                        (
                            pipeline.foreground_workspace(&self.device, target, size),
                            image.clone(),
                        )
                    } else {
                        let work = pipeline.workspace(&self.device, target, size);
                        let filtered = crate::image::GpuImage::from_view(
                            &self.device,
                            &self.atlas_texture.layout,
                            work.output_view(),
                        );
                        (work, filtered)
                    });
                    self.filter_allocations += 1;
                } else {
                    self.filter_reuses += 1;
                }
                let (work, image) = workspace.as_mut().unwrap();
                let profile =
                    if pipeline.supports_pass_timing() {
                        self.pending_gpu_slot.zip(self.gpu_timer.as_mut()).and_then(
                            |(slot, timer)| timer.foreground_pass(slot, [x, y], size, blur.sigma),
                        )
                    } else {
                        None
                    };
                let pixels =
                    if let Some(filters) = filters.filter(|_| pipeline.supports_pass_timing()) {
                        pipeline.queue_compute_job(
                            &self.queue,
                            work,
                            blur,
                            layer.source_ink,
                            filters,
                            profile,
                        )
                    } else {
                        let timestamps = profile.as_ref().map(|(query_set, start)| {
                            wgpu::ComputePassTimestampWrites {
                                query_set,
                                beginning_of_pass_write_index: Some(*start),
                                end_of_pass_write_index: Some(*start + 1),
                            }
                        });
                        pipeline.encode(
                            &self.queue,
                            encoder,
                            work,
                            blur,
                            layer.source_ink,
                            timestamps,
                        )
                    };
                let taps = 2 * (4. * blur.sigma).ceil() as u64 + 1;
                self.batch_stats.foreground_filter_pixels += pixels;
                self.batch_stats.foreground_filter_samples += pixels * taps;
                (image.clone(), work.output_view().clone())
            } else {
                (image, self.target.as_ref().unwrap().view.clone())
            };
            LayerRaster { image, view }
        });
        let child_buffers = LayerBuffers {
            frame: std::mem::replace(&mut self.frame, parent_buffers.frame),
            bind: std::mem::replace(&mut self.bind, parent_buffers.bind),
            instances: std::mem::replace(&mut self.instances, parent_buffers.instances),
            capacity: std::mem::replace(&mut self.capacity, parent_buffers.capacity),
        };
        if let (Some(target), Some(image)) = (self.target.take(), resource) {
            let contents = (result.is_ok() && reusable).then(|| LayerContents {
                version: LayerVersion::new(layer, filter_key),
                local: (filter_key.is_none() && self.layer_content_scratch.update(layer).is_some())
                    .then(|| Box::new(std::mem::take(&mut self.layer_content_scratch))),
                submitted: false,
            });
            if contents.is_some() {
                self.pending_layer_writes.push(slot);
            }
            self.layer_pool[slot] = Some(LayerTarget {
                target,
                last_used_frame: self.layer_raster_frame,
                image,
                blur: workspace,
                buffers: child_buffers,
                contents,
            });
        }
        self.target = parent_target;
        self.pass_scratch.clear_references();
        self.layer_pass_scratch[depth - 1] =
            std::mem::replace(&mut self.pass_scratch, parent_scratch);
        self.inherited_backdrop = parent_context;
        self.layer_depth -= 1;
        result
    }

    fn available_layer_slot(
        &self,
        size: [u32; 2],
        usage: wgpu::TextureUsages,
        keep_recent: bool,
    ) -> Option<usize> {
        let mut unused = None;
        let mut empty = None;
        let mut recent = None;
        for (slot, entry) in self.layer_pool.iter().enumerate() {
            if self.layer_used[slot] {
                continue;
            }
            let Some(entry) = entry else {
                empty.get_or_insert(slot);
                continue;
            };
            if entry.target.size != size || !entry.target.texture.usage().contains(usage) {
                continue;
            }
            let age = self.layer_raster_frame.wrapping_sub(entry.last_used_frame);
            if keep_recent
                && age <= PHASE_HISTORY_FRAMES
                && entry
                    .contents
                    .as_ref()
                    .is_some_and(|contents| contents.submitted && contents.local.is_some())
            {
                // A phase used several frames ago is closer to returning
                // during steady subpixel motion than the last phase.
                if recent.is_none_or(|(_, newest)| age < newest) {
                    recent = Some((slot, age));
                }
                continue;
            }
            if entry
                .contents
                .as_ref()
                .is_none_or(|contents| !contents.version.is_live())
            {
                return Some(slot);
            }
            unused.get_or_insert(slot);
        }
        if unused.is_some() {
            return unused;
        }
        if let Some((slot, _)) = recent {
            let bytes = self
                .layer_pool
                .iter()
                .flatten()
                .map(LayerTarget::bytes)
                .sum::<u64>();
            let replacement = self.layer_pool[slot].as_ref().unwrap().bytes();
            if self.layer_pool.len() >= 128 || bytes + replacement > PHASE_HISTORY_POOL_BYTES {
                return Some(slot);
            }
        }
        empty
    }
}
