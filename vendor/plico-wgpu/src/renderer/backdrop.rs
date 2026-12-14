use super::*;

/// Sampling requirements resolved while preparing the laid-out scene.
#[derive(Clone, Copy)]
pub(crate) struct BackdropSampling {
    pub(crate) gaussian: Option<plico_renderer::BackdropGaussian>,
    prefilter_sigma: Option<f32>,
    pub(crate) reach: f32,
}

impl BackdropSampling {
    pub(crate) fn new(effect: &plico_renderer::ShaderEffect) -> Self {
        let gaussian = effect.backdrop_gaussian_plan();
        let prefilter = effect.prefilter_backdrop();
        let scale = effect.device_scale();
        let reach = gaussian
            .map(|plan| plan.reach)
            .or_else(|| prefilter.map(|sigma| (3. * sigma * scale).ceil() + 1.))
            .unwrap_or_default();
        Self {
            gaussian,
            prefilter_sigma: prefilter.map(|sigma| sigma * scale),
            reach,
        }
    }

    pub(crate) fn region(self, rect: [f32; 4], size: [u32; 2]) -> [u32; 4] {
        let [x, y, width, height] = rect;
        let reach = self.reach;
        let desired_left = (x - reach).floor() as i64;
        let desired_top = (y - reach).floor() as i64;
        let down = self.gaussian.map_or(1, |plan| plan.down);
        let extent = |end: f32, start: i64, limit: u32| {
            let limit = limit.max(1);
            let span = (end.ceil() as i64)
                .saturating_sub(start)
                .clamp(1, i64::from(limit)) as u32;
            span.div_ceil(down).saturating_mul(down).min(limit)
        };
        // Slide an edge-clipped window inward instead of shrinking it. Equal-size
        // effects then retain equal-size snapshots and can share an array capture;
        // the mapping still addresses their original physical coordinates.
        let width = extent(x + width + reach, desired_left, size[0]);
        let height = extent(y + height + reach, desired_top, size[1]);
        let left = desired_left.clamp(0, i64::from(size[0].saturating_sub(width))) as u32;
        let top = desired_top.clamp(0, i64::from(size[1].saturating_sub(height))) as u32;
        [left, top, width, height]
    }

    pub(super) fn fixed_plan(
        self,
        device: &wgpu::Device,
        [_, _, width, height]: [u32; 4],
        force_generic: bool,
    ) -> Option<plico_renderer::BackdropGaussian> {
        self.gaussian.filter(|plan| {
            !force_generic
                && width.is_multiple_of(plan.down)
                && height.is_multiple_of(plan.down)
                && crate::backdrop_gaussian::GaussianBackdrops::supported(device)
        })
    }

    pub(crate) fn levels(self, [_, _, width, height]: [u32; 4]) -> u32 {
        crate::backdrop_prefilter::levels(width, height, self.prefilter_sigma)
    }
}

fn output_scissor(
    rect: [f32; 4],
    clip: [f32; 4],
    mask: Option<[f32; 4]>,
    origin: [f32; 2],
    size: [u32; 2],
) -> Option<[u32; 4]> {
    let [x, y, width, height] = rect;
    let [cx, cy, cw, ch] = clip;
    let mut left = x.max(cx - origin[0]);
    let mut top = y.max(cy - origin[1]);
    let mut right = (x + width).min(cx + cw - origin[0]);
    let mut bottom = (y + height).min(cy + ch - origin[1]);
    if let Some([mx, my, mw, mh]) = mask {
        left = left.max(mx - origin[0]);
        top = top.max(my - origin[1]);
        right = right.min(mx + mw - origin[0]);
        bottom = bottom.min(my + mh - origin[1]);
    }
    left = left.floor().max(0.);
    top = top.floor().max(0.);
    right = right.ceil().min(size[0] as f32);
    bottom = bottom.ceil().min(size[1] as f32);
    (right > left && bottom > top).then(|| {
        let left = left as u32;
        let top = top as u32;
        [left, top, right as u32 - left, bottom as u32 - top]
    })
}

pub(super) fn effect_output_scissor(
    instance: Instance,
    origin: [f32; 2],
    size: [u32; 2],
) -> Option<[u32; 4]> {
    output_scissor(
        [
            instance.rect[0] - origin[0],
            instance.rect[1] - origin[1],
            instance.rect[2],
            instance.rect[3],
        ],
        instance.clip,
        (instance.clip_params[2] != 0.).then_some(instance.mask_rect),
        origin,
        size,
    )
}

impl Renderer {
    pub(super) fn backdrop_sampling(
        &self,
        effect: &plico_renderer::ShaderEffect,
        rect: [f32; 4],
        origin: [f32; 2],
        size: [u32; 2],
    ) -> (
        BackdropSampling,
        [u32; 4],
        Option<crate::backdrop_gaussian::ReadKey>,
    ) {
        if self.layer_depth == 0
            && origin == [0.; 2]
            && let Some(read) = self.backdrop_read_keys.get(&effect.id()).copied().flatten()
            && read.rect == rect
            && read.size == size
        {
            return (read.sampling, read.capture_region, Some(read));
        }
        let [x, y, width, height] = rect;
        let sampling = BackdropSampling::new(effect);
        (
            sampling,
            sampling.region([x - origin[0], y - origin[1], width, height], size),
            None,
        )
    }

    pub(super) fn plan_backdrops(
        &self,
        instances: &[Instance],
        origin: [f32; 2],
        size: [u32; 2],
        enabled: bool,
    ) -> crate::backdrop_batch::Plan {
        if !enabled || self.pass_scratch.backdrops.len() < 2 {
            return crate::backdrop_batch::Plan::default();
        }
        let mut requests = Vec::new();
        for (index, i) in instances.iter().enumerate() {
            if i.color[3] != 2. || effect_output_scissor(*i, origin, size).is_none() {
                continue;
            }
            let [x, y, w, h] = i.rect;
            let [cx, cy, cw, ch] = i.clip;
            // Match the actual marker's visibility test, not the AA-inflated
            // write bound: an offscreen future member must never be copied early.
            if x.max(cx).max(origin[0]) >= (x + w).min(cx + cw).min(origin[0] + size[0] as f32)
                || y.max(cy).max(origin[1]) >= (y + h).min(cy + ch).min(origin[1] + size[1] as f32)
            {
                continue;
            }
            let effect = &self.pass_scratch.backdrops[i.config[3] as usize];
            let (sampling, region, read) = self.backdrop_sampling(effect, i.rect, origin, size);
            let gaussian = sampling.fixed_plan(&self.device, region, self.force_generic_backdrop);
            if gaussian.is_none() && sampling.gaussian.is_some() {
                continue;
            }
            let gaussian = gaussian.map(|plan| crate::backdrop_gaussian::Request {
                region,
                plan,
                key: read.map(|read| (effect.id(), read.command)),
            });
            let levels = sampling.levels(region);
            let snapshot = crate::backdrop_pool::SnapshotKey::from_read(effect.id(), read, levels);
            if let (Some(request), Some(read), Some(pool)) =
                (gaussian, read, self.backdrop_gaussian.as_ref())
                && read.unchanged_region == Some(region)
                && pool.has_snapshot(request)
            {
                // An unchanged input can still require a capture after a cache trim.
                continue;
            }
            if gaussian.is_none()
                && snapshot.is_some_and(|key| self.backdrop_pool.has_snapshot(key))
            {
                continue;
            }
            requests.push(crate::backdrop_batch::Request {
                instance: index,
                region,
                gaussian,
                levels,
                snapshot,
            });
        }
        crate::backdrop_batch::Plan::new(&requests, |index| {
            backdrop_write_bounds(instances[index], origin, size)
        })
    }
}

fn backdrop_write_bounds(i: Instance, origin: [f32; 2], size: [u32; 2]) -> Option<kurbo::Rect> {
    let [x, y, w, h] = i.rect;
    let [cx, cy, cw, ch] = i.clip;
    if i.color[3] == 2. {
        // The fused shader draws strictly inside this integer scissor,
        // so its writes have no additional vertex coverage fringe.
        effect_output_scissor(i, origin, size).map(|[x, y, w, h]| {
            kurbo::Rect::new(
                f64::from(x),
                f64::from(y),
                f64::from(x + w),
                f64::from(y + h),
            )
        })
    } else {
        let mut output = kurbo::Rect::new(
            f64::from(x - origin[0] - 1.),
            f64::from(y - origin[1] - 1.),
            f64::from(x + w - origin[0] + 1.),
            f64::from(y + h - origin[1] + 1.),
        )
        .intersect(kurbo::Rect::new(
            f64::from(cx - origin[0] - 1.),
            f64::from(cy - origin[1] - 1.),
            f64::from(cx + cw - origin[0] + 1.),
            f64::from(cy + ch - origin[1] + 1.),
        ));
        if i.clip_params[2] != 0. {
            let [mx, my, mw, mh] = i.mask_rect;
            output = output.intersect(kurbo::Rect::new(
                f64::from(mx - origin[0]),
                f64::from(my - origin[1]),
                f64::from(mx + mw - origin[0]),
                f64::from(my + mh - origin[1]),
            ));
        }
        (output.width() > 0. && output.height() > 0.).then_some(output)
    }
}

pub(super) fn account_fixed_snapshot(
    stats: &mut FrameBatchStats,
    [_, _, width, height]: [u32; 4],
    plan: plico_renderer::BackdropGaussian,
    passes: u64,
) {
    let down = u64::from(plan.down > 1);
    let blur = 2 * u64::from(plan.reduced_sigma > 0.);
    let reduced_pixels = u64::from(width / plan.down) * u64::from(height / plan.down);
    stats.backdrop_textures += 1 + down + blur;
    stats.backdrop_bytes +=
        4 * (u64::from(width) * u64::from(height) + (down + blur) * reduced_pixels);
    stats.backdrop_mip_passes += passes;
    stats.backdrop_filter_pixels += passes * reduced_pixels;
}

pub(super) type BackdropSnapshot = (wgpu::TextureView, wgpu::TextureView);

pub(super) struct GroupComposite {
    pub output: wgpu::TextureView,
    pub backdrop: wgpu::TextureView,
    pub backdrop_origin: [f32; 2],
    pub marker: Instance,
    pub alpha: f32,
}

impl Renderer {
    pub(super) fn composite_backdrop_group(
        &mut self,
        group: GroupComposite,
        origin: [f32; 2],
        [width, height]: [u32; 2],
        areas: &[[u32; 4]],
        pass: &mut wgpu::RenderPass<'_>,
    ) -> u64 {
        let i = group.marker;
        let mask_bind = RunMask::of(&i).binding(
            &self.atlas_texture.bind,
            self.path_masks.as_ref(),
            &self.pass_scratch.images,
        );
        let [x, y, w, h] = i.rect;
        let composite = [
            [x - origin[0], y - origin[1], w, h],
            i.clip,
            i.mask_rect,
            [origin[0], origin[1], i.clip_params[2], i.clip_params[0]],
        ];
        let mix = [
            group.alpha,
            0.,
            origin[0] - group.backdrop_origin[0],
            origin[1] - group.backdrop_origin[1],
        ];
        let compositor = self.backdrop_compositor.get_or_insert_default();
        compositor.prepare_pipeline(&self.device, &self.atlas_texture.layout);
        let mut draws = 0;
        for &[rx, ry, rw, rh] in areas {
            let x0 = (x - origin[0]).floor().max(rx as f32).max(0.) as u32;
            let y0 = (y - origin[1]).floor().max(ry as f32).max(0.) as u32;
            let x1 = (x + w - origin[0])
                .ceil()
                .min((rx + rw).min(width) as f32)
                .max(0.) as u32;
            let y1 = (y + h - origin[1])
                .ceil()
                .min((ry + rh).min(height) as f32)
                .max(0.) as u32;
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            if draws == 0 {
                let uniforms =
                    compositor.prepare_uniforms(&self.device, &self.queue, composite, mix);
                compositor.bind(
                    &self.device,
                    &group.output,
                    &group.backdrop,
                    mask_bind,
                    &uniforms,
                    pass,
                );
            }
            pass.set_scissor_rect(x0, y0, x1 - x0, y1 - y0);
            pass.draw(0..3, 0..1);
            draws += 1;
        }
        draws
    }

    pub(super) fn capture_backdrop_group(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        requests: &[crate::backdrop_batch::Request],
    ) -> Vec<BackdropSnapshot> {
        let texture = &self.target.as_ref().expect("live backdrop target").texture;
        if requests[0].gaussian.is_some() {
            let fixed: Vec<_> = requests
                .iter()
                .map(|request| request.gaussian.unwrap())
                .collect();
            let views = self
                .backdrop_gaussian
                .get_or_insert_with(|| {
                    crate::backdrop_gaussian::GaussianBackdrops::new(&self.device)
                })
                .encode_group(&self.device, &self.queue, encoder, texture, &fixed);
            self.batch_stats.backdrop_copies += fixed.len() as u64;
            return views
                .into_iter()
                .zip(fixed)
                .map(|((filtered, original, passes), request)| {
                    account_fixed_snapshot(
                        &mut self.batch_stats,
                        request.region,
                        request.plan,
                        passes,
                    );
                    (filtered, original)
                })
                .collect();
        }
        let views = crate::backdrop_batch::capture(
            &self.device,
            encoder,
            texture,
            requests,
            &mut self.backdrop_batch_prefilter,
            &mut self.backdrop_pool,
        );
        let levels = requests.iter().map(|r| r.levels).max().unwrap();
        let [_, _, width, height] = requests[0].region;
        let bytes = crate::backdrop_prefilter::bytes(width, height, levels);
        let slices = requests.len() as u64;
        self.batch_stats.backdrop_copies += slices;
        self.batch_stats.backdrop_textures += 1;
        self.batch_stats.backdrop_mip_passes += u64::from(levels - 1);
        self.batch_stats.backdrop_bytes += bytes * slices;
        self.batch_stats.backdrop_filter_pixels +=
            (bytes / 4 - u64::from(width) * u64::from(height)) * slices;
        views.into_iter().map(|view| (view.clone(), view)).collect()
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn capture_backdrop(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target: &wgpu::Texture,
    prefilter: &mut Option<crate::backdrop_prefilter::Prefilter>,
    gaussian: &mut Option<crate::backdrop_gaussian::GaussianBackdrops>,
    textures: &mut crate::backdrop_pool::Pool,
    stats: &mut FrameBatchStats,
    encoder: &mut wgpu::CommandEncoder,
    effect: &plico_renderer::ShaderEffect,
    region: [u32; 4],
    plan: Option<plico_renderer::BackdropGaussian>,
    levels: u32,
    read: Option<crate::backdrop_gaussian::ReadKey>,
) -> BackdropSnapshot {
    let [left, top, width, height] = region;
    if let Some(plan) = plan {
        let (view, original, passes) = gaussian
            .get_or_insert_with(|| crate::backdrop_gaussian::GaussianBackdrops::new(device))
            .encode(
                device,
                queue,
                encoder,
                target,
                crate::backdrop_gaussian::Request {
                    region,
                    plan,
                    key: read.map(|read| (effect.id(), read.command)),
                },
            );
        stats.backdrop_copies += 1;
        account_fixed_snapshot(stats, region, plan, passes);
        (view, original)
    } else {
        let mip_levels = levels;
        stats.backdrop_copies += 1;
        stats.backdrop_textures += 1;
        stats.backdrop_mip_passes += u64::from(mip_levels - 1);
        let bytes = crate::backdrop_prefilter::bytes(width, height, mip_levels);
        stats.backdrop_bytes += bytes;
        stats.backdrop_filter_pixels += bytes / 4 - u64::from(width) * u64::from(height);
        let backdrop = textures.acquire(
            device,
            [width, height],
            1,
            mip_levels,
            crate::backdrop_pool::Kind::Single,
        );
        backdrop.retain_snapshots(std::iter::once(
            crate::backdrop_pool::SnapshotKey::from_read(effect.id(), read, levels),
        ));
        encoder.copy_texture_to_texture(
            crate::texture::copy_at(target, [left, top, 0]),
            backdrop.texture.as_image_copy(),
            crate::texture::extent_2d([width, height]),
        );
        if mip_levels > 1 {
            prefilter
                .get_or_insert_with(|| crate::backdrop_prefilter::Prefilter::new(device))
                .encode(device, encoder, backdrop);
        }
        let view = backdrop.sampled_view(0, mip_levels);
        (view.clone(), view)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_backdrop(
    effects: &mut Option<crate::shader::ShaderRenderer>,
    device: &wgpu::Device,
    pass: &mut wgpu::RenderPass<'_>,
    effect: &plico_renderer::ShaderEffect,
    snapshot: &BackdropSnapshot,
    [left, top, width, height]: [u32; 4],
    fixed_gaussian: bool,
    mask_layout: &wgpu::BindGroupLayout,
    mask: &wgpu::BindGroup,
    instance: Instance,
    origin: [f32; 2],
    scissors: impl Iterator<Item = [u32; 4]>,
) -> u64 {
    let [x, y, w, h] = instance.rect;
    let [x, y] = [x - origin[0], y - origin[1]];
    let mapping = [
        (x - left as f32) / width as f32,
        (y - top as f32) / height as f32,
        w / width as f32,
        h / height as f32,
    ];
    let composite = [
        [x, y, w, h],
        instance.clip,
        instance.mask_rect,
        [
            origin[0],
            origin[1],
            instance.clip_params[2],
            instance.clip_params[0],
        ],
    ];
    let effects = effects.get_or_insert_with(|| {
        let mut effects = crate::shader::ShaderRenderer::new(device);
        effects.begin_frame();
        effects
    });
    effects.render_backdrop_direct(
        effect,
        &snapshot.0,
        &snapshot.1,
        mapping,
        composite,
        [1., f32::from(fixed_gaussian), 0., 0.],
        mask_layout,
        mask,
        device,
        pass,
        scissors,
    )
}

#[cfg(test)]
mod tests {
    use super::{BackdropSampling, output_scissor};

    #[test]
    fn backdrop_region_bounds_large_transformed_effects_by_the_target() {
        let sampling = BackdropSampling {
            gaussian: None,
            prefilter_sigma: None,
            reach: 1.,
        };
        assert_eq!(
            sampling.region([-1e30, -1e30, 2e30, 2e30], [400, 180]),
            [0, 0, 400, 180]
        );
    }

    #[test]
    fn effect_output_scissor_intersects_canvas_clip_mask_origin_and_target() {
        assert_eq!(
            output_scissor(
                [0., 0., 100., 100.],
                [40., 25., 20., 10.],
                None,
                [10., 5.],
                [80, 60],
            ),
            Some([30, 20, 20, 10])
        );
        assert_eq!(
            output_scissor(
                [0., 0., 100., 100.],
                [40., 25., 20., 10.],
                Some([42.25, 26.5, 4., 3.]),
                [10., 5.],
                [80, 60],
            ),
            Some([32, 21, 5, 4])
        );
        assert_eq!(
            output_scissor(
                [-20., -10., 100., 100.],
                [-100., -100., 400., 400.],
                None,
                [0., 0.],
                [40, 30],
            ),
            Some([0, 0, 40, 30])
        );
        assert_eq!(
            output_scissor(
                [0., 0., 10., 10.],
                [20., 20., 5., 5.],
                None,
                [0., 0.],
                [100, 100],
            ),
            None
        );
    }
}
