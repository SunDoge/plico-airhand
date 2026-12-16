//! Per-image redraw for explicitly preserved, rotating render targets.
//! Like MyGO's Linux framePool.since, accumulate changes since the acquired
//! buffer was last written. An unknown or expired image needs a full draw.

use super::{Scene, SceneFramePlan};
use crate::{Error, Renderer, Result, renderer::Drawable};
use plico_renderer::damage::DamageRects;
use std::{borrow::Cow, collections::VecDeque};

const HISTORY: usize = 6;

struct Update {
    image: usize,
    regions: Option<Vec<[u32; 4]>>,
}

/// One history per pool, discarded on reconfiguration or any failed frame.
/// Entries record the logical changes, never the larger per-image repair.
#[derive(Default)]
pub(crate) struct ImageHistory {
    recent: VecDeque<Update>,
}

impl ImageHistory {
    pub(crate) fn reset(&mut self) {
        self.recent.clear();
    }

    #[cfg(all(target_os = "linux", feature = "window"))]
    pub(crate) fn has_baseline(&self) -> bool {
        !self.recent.is_empty()
    }

    pub(crate) fn repair<'a>(
        &self,
        image: usize,
        plan: &'a SceneFramePlan,
    ) -> Cow<'a, SceneFramePlan> {
        // A full redraw or the most recently presented image needs no repair.
        if plan.regions.is_none()
            || self
                .recent
                .front()
                .is_some_and(|entry| entry.image == image)
        {
            return Cow::Borrowed(plan);
        }
        Cow::Owned(SceneFramePlan {
            prepared: plan.prepared.clone(),
            size: plan.size,
            background: plan.background,
            regions: self.regions(image, plan),
        })
    }

    fn regions(&self, image: usize, plan: &SceneFramePlan) -> Option<Vec<[u32; 4]>> {
        let current = plan.regions.as_deref()?;
        let age = self.recent.iter().position(|entry| entry.image == image)?;
        let mut frames: [&[[u32; 4]]; HISTORY] = [&[]; HISTORY];
        frames[0] = current;
        for (slot, change) in frames[1..].iter_mut().zip(&self.recent).take(age) {
            *slot = change.regions.as_deref()?;
        }
        let merged = DamageRects::merge_scissors(plan.size, &frames[..=age]);
        plan.repair_scissors(merged)
    }

    // Transfer the original damage, not the expanded repair. Any subsequent
    // replay of this plan must reproduce the full frame on a different target.
    pub(crate) fn presented(&mut self, image: usize, plan: &mut SceneFramePlan) {
        if plan.regions.is_none() {
            self.reset();
        } else if self.recent.len() == HISTORY {
            self.recent.pop_back();
        }
        self.recent.push_front(Update {
            image,
            regions: plan.regions.take(),
        });
    }
}

/// Renders to a fixed pool of persistent RGBA8 images, such as buffers
/// managed by a compositor. The host owns acquire/release synchronization.
/// The images must be distinct and keep their contents between renders.
/// Never pass ordinary wgpu surface images, whose pixels are undefined
/// after presentation.
///
/// The renderer is exclusively owned so an unrelated frame cannot advance
/// this pool's damage baseline.
pub struct RetainedImages {
    renderer: Renderer,
    size: [u32; 2],
    views: Vec<wgpu::TextureView>,
    history: ImageHistory,
}

impl RetainedImages {
    /// Use single-sample RGBA8 render attachments from the renderer's device.
    /// Recreate the pool after resize or image replacement.
    pub fn new(mut renderer: Renderer, images: &[wgpu::Texture]) -> Result<Self> {
        let Some(first) = images.first() else {
            return Err(Error::InvalidInput {
                reason: "empty retained image pool".into(),
            });
        };
        let size = [first.width(), first.height()];
        for (index, image) in images.iter().enumerate() {
            if image.size() != first.size()
                || image.format() != wgpu::TextureFormat::Rgba8Unorm
                || image.dimension() != wgpu::TextureDimension::D2
                || image.depth_or_array_layers() != 1
                || image.sample_count() != 1
                || image.mip_level_count() != 1
                || !image
                    .usage()
                    .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
                || images[..index].contains(image)
            {
                return Err(Error::InvalidInput {
                    reason: format!("invalid or duplicate retained image at index {index}"),
                });
            }
        }
        let views = images
            .iter()
            .map(|image| image.create_view(&Default::default()))
            .collect();
        renderer.invalidate_scene_damage();
        Ok(Self {
            renderer,
            size,
            views,
            history: ImageHistory::default(),
        })
    }

    /// Forget all pixel history after a failed presentation or external write.
    pub fn invalidate(&mut self) {
        self.history.reset();
        self.renderer.invalidate_scene_damage();
    }

    /// Update an acquired image. Returns false only when that specific image
    /// already contains the requested pixels, even if other images are newer.
    pub fn render(&mut self, index: usize, scene: &Scene, background: [f32; 4]) -> Result<bool> {
        let result = self.render_inner(index, scene, background);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn render_inner(&mut self, index: usize, scene: &Scene, background: [f32; 4]) -> Result<bool> {
        let view = self.views.get(index).ok_or_else(|| Error::InvalidInput {
            reason: format!("retained image index {index} out of range"),
        })?;
        let mut plan = self
            .renderer
            .plan_scene_frame(scene, self.size, background, true)?;
        if !plan.prepared.reusable_raster() {
            // Backdrop reads require a sampleable intermediate. It may be stale.
            self.history.reset();
            plan.regions = None;
            self.renderer
                .submit_scene_plan(plan, view, wgpu::TextureFormat::Rgba8Unorm)?;
            return Ok(true);
        }
        let repaired = self.history.repair(index, &plan);
        if repaired.unchanged() {
            return Ok(false);
        }
        let encoder = self.renderer.encode_scene_target(
            &repaired,
            Some(Drawable {
                view,
                preserved: true,
            }),
        )?;
        self.renderer.submit_frame_commands(encoder)?;
        self.history.presented(index, &mut plan);
        Ok(true)
    }

    /// Release the image views and return the renderer with its ordinary
    /// offscreen history invalidated.
    pub fn into_renderer(mut self) -> Renderer {
        self.invalidate();
        self.renderer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kurbo::{Affine, Rect};
    use peniko::{Color, Fill};
    use plico_renderer::{ShaderEffectId, ShaderEffectSource, TextContext, widget::PaintContext};

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn damage_history_reuses_partial_frame_storage() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut plan = renderer
            .plan_scene_frame(&Scene::new(), [120, 64], [0.; 4], true)
            .unwrap();
        let mut history = ImageHistory::default();
        let regions = vec![[1, 2, 3, 4]];
        let allocation = regions.as_ptr();
        plan.regions = Some(regions);
        history.presented(0, &mut plan);
        assert!(plan.regions.is_none());
        assert_eq!(
            history.recent[0].regions.as_ref().unwrap().as_ptr(),
            allocation
        );

        plan.regions = Some(vec![[5, 6, 7, 8]]);
        assert!(matches!(history.repair(0, &plan), Cow::Borrowed(_)));
        assert!(history.repair(1, &plan).regions.is_none());
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn rotating_images_repair_missed_frames_and_recover_after_reset() {
        let renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut oracle = pollster::block_on(Renderer::new()).unwrap();
        let gpu = renderer.external_gpu_context();
        let size = [120, 64];
        let images: Vec<_> = (0..4)
            .map(|_| {
                crate::texture::create_2d(
                    &gpu.device,
                    Some("rotating image"),
                    crate::texture::extent_2d(size),
                    1,
                    wgpu::TextureFormat::Rgba8Unorm,
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                )
            })
            .collect();
        let mut pool = RetainedImages::new(renderer, &images).unwrap();
        let layout = crate::readback::Layout { size, pitch: 512 };
        let readback = layout.allocate(&gpu.device, "presented pixels");
        let mut scene = Scene::new();
        let mut bg = [0.2, 0.4, 0.6, 1.];
        for (step, index) in [
            0, 1, 2, 3, 0, 1, 1, 3, 1, 0, 1, 3, 1, 0, 3, 2, 2, 3, 0, 1, 0, 1,
        ]
        .into_iter()
        .enumerate()
        {
            match step {
                6..=8 => (),
                19 => {
                    let mut text = TextContext::new();
                    let mut paint = PaintContext::new(120., 64., 1., &mut text);
                    let effect=ShaderEffectSource::with_backdrop(
                        "fn plico_effect(uv:vec2f)->vec4f { let c=plico_backdrop_at(uv); return vec4f(c.bgr,c.a); }",
                        true,
                    ).unwrap();
                    paint.draw_shader_effect(
                        ShaderEffectId::new(),
                        effect,
                        0.,
                        [].as_slice().into(),
                    );
                    scene.append_scene(paint.finish(), Affine::IDENTITY);
                }
                16 => pool.invalidate(),
                17 => bg[0] = 0.9,
                18 => assert!(pool.render(10, &scene, bg).is_err()),
                _ => {
                    let x = f64::from((step * 13 % 97) as u32);
                    scene = Scene::new();
                    scene.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        Color::from_rgba8(200, 20, 10, 178),
                        None,
                        &Rect::new(x, 8., x + 12., 23.),
                    );
                }
            }
            let changed = pool.render(index, &scene, bg).unwrap();
            assert_eq!(changed, !matches!(step, 6 | 8), "step {step}");
            if step == 19 {
                assert!(pool.history.recent.is_empty());
            }
            let expected = oracle.render_scene(&scene, size, bg, false).unwrap();
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            layout.copy(&mut encoder, &images[index], &readback);
            gpu.queue.submit([encoder.finish()]);
            let rx = layout.map(&readback);
            gpu.device
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            rx.recv().unwrap().unwrap();
            let actual = layout.pixels(&readback).unwrap();
            assert!(actual == expected, "step {step}, image {index}");
        }
        let mut renderer = pool.into_renderer();
        assert_eq!(
            renderer.render_scene(&scene, size, bg, true).unwrap(),
            oracle.render_scene(&scene, size, bg, false).unwrap()
        );
        assert!(RetainedImages::new(renderer, &[images[0].clone(), images[0].clone()]).is_err());
    }
}
