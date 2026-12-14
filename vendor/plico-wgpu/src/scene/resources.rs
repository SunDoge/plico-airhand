use super::PreparedScene;
use plico_renderer::ShaderEffect;
use rustc_hash::FxHashSet;
use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

impl PreparedScene {
    pub(crate) fn image_source_snapshot(&self) -> Option<NonZeroU64> {
        if !self.has_image_sources || self.draw_count() < 128 {
            return None;
        }
        // This identity owns no scene or image data and cannot be reused by
        // a different allocation at the same address.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Some(*self.image_source_snapshot.get_or_init(|| {
            NonZeroU64::new(NEXT.fetch_add(1, Ordering::Relaxed)).expect("image snapshot identity")
        }))
    }

    /// Image retention tracks source IDs. The order of the draws using each
    /// resource is irrelevant here and stays in the painter stream.
    pub(crate) fn visit_image_sources(&self, visit: &mut impl FnMut(u64)) {
        if !self.has_image_sources {
            return;
        }
        let count = self.payloads.images.len()
            + self.payloads.coverage_paths.len()
            + self.payloads.masks.len();
        // Build the table on reuse. Small or mostly unique payloads can
        // continue visiting their source IDs directly without extra storage.
        let cached = (count >= 128 && self.image_sources_visited.replace(true))
            .then(|| {
                self.image_sources.get_or_init(|| {
                    let sources: FxHashSet<_> = self.local_image_sources().collect();
                    (sources.len() <= count / 2).then(|| sources.into_iter().collect())
                })
            })
            .and_then(Option::as_deref);
        if let Some(sources) = cached {
            sources.iter().copied().for_each(&mut *visit);
        } else {
            self.local_image_sources().for_each(&mut *visit);
        }
        for layer in &self.payloads.layers {
            layer.scene.visit_image_sources(visit);
        }
        for run in &self.replay_runs {
            run.scene.visit_image_sources(visit);
        }
    }

    fn local_image_sources(&self) -> impl Iterator<Item = u64> + '_ {
        self.payloads
            .images
            .iter()
            .map(|image| image.image.data.id())
            .chain(
                self.payloads
                    .coverage_paths
                    .iter()
                    .map(|path| path.image.data.id()),
            )
            .chain(self.payloads.masks.iter().map(|mask| mask.image.data.id()))
    }

    /// Keep one visit per occurrence. Effect targets and resource budgets
    /// count repeated use of the same effect separately.
    pub(crate) fn visit_effect_sources(&self, visit: &mut impl FnMut(&ShaderEffect)) {
        // A directly replayed fill run cannot contain an effect.
        if !self.has_effects {
            return;
        }
        for (effect, _) in &self.payloads.effects {
            visit(effect);
        }
        for layer in &self.payloads.layers {
            layer.scene.visit_effect_sources(visit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Draw, Renderer};
    use kurbo::{Affine, Circle, Rect, Shape};
    use peniko::{Blob, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
    use plico_renderer::{Scene, ShaderEffectId, ShaderEffectSource, TextContext};
    use std::{collections::HashMap, sync::Arc};

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn resource_tables_preserve_sources_when_replay_runs_deduplicate() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let image = ImageBrush::new(ImageData {
            data: Blob::new(Arc::new(vec![255; 4])),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::AlphaPremultiplied,
            width: 1,
            height: 1,
        });
        let mut run = Scene::new();
        run.push_clip_layer(Affine::IDENTITY, &Circle::new((24., 24.), 21.));
        for i in 0..160 {
            let x = f64::from(i % 16) * 2.5 + 4.;
            let y = f64::from(i / 16) * 4. + 4.;
            run.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                peniko::Color::WHITE,
                None,
                &Rect::new(x, y, x + 2., y + 4.),
            );
            run.draw_image((&image).into(), Affine::translate((x, y)));
        }
        run.pop_layer();

        let id = ShaderEffectId::new();
        let mut text = TextContext::new();
        let mut paint = plico_renderer::widget::PaintContext::new(32., 32., 1., &mut text);
        paint.draw_shader_effect(
            id,
            ShaderEffectSource::new("fn plico_effect(uv: vec2f) -> vec4f { return vec4f(1.); }")
                .unwrap(),
            0.,
            [].into(),
        );
        let effect = paint.finish();
        let mut scene = Scene::new();
        scene.append_cached_scene(run.clone(), Affine::IDENTITY);
        scene.push_layer(
            peniko::BlendMode::default(),
            0.5,
            Affine::IDENTITY,
            &Rect::new(0., 0., 64., 64.),
            None,
        );
        scene.draw_image((&image).into(), Affine::scale(32.));
        scene.append_scene(effect.clone(), Affine::IDENTITY);
        scene.pop_layer();
        scene.append_scene(effect, Affine::IDENTITY);
        scene.append_cached_scene(run, Affine::IDENTITY);
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &Circle::new((51., 51.), 8.).to_path(0.1),
        );
        let prepared = renderer.prepare_scene(&scene, [64, 64]).unwrap();
        assert_eq!(prepared.replay_runs.len(), 2);

        fn walk(
            scene: &PreparedScene,
            images: &mut impl FnMut(u64),
            effects: &mut impl FnMut(&ShaderEffect),
        ) {
            for draw in scene.draw_iter() {
                match draw {
                    Draw::Image(image)
                    | Draw::PositionedGlyph(crate::image::PositionedGlyph(image)) => {
                        images(image.image.data.id());
                    }
                    Draw::CoveragePath(image) => images(image.image.data.id()),
                    Draw::SetMask(mask) => images(mask.image.data.id()),
                    Draw::SetCoverage(mask) => images(mask.image.data.id()),
                    Draw::Effect(effect, _) => effects(effect),
                    Draw::Layer(layer) => walk(&layer.scene, images, effects),
                    _ => {}
                }
            }
        }

        let mut expected_images = FxHashSet::default();
        let mut expected_effects = HashMap::new();
        walk(
            &prepared,
            &mut |image| {
                expected_images.insert(image);
            },
            &mut |effect| *expected_effects.entry(effect.id()).or_insert(0) += 1,
        );
        let mut effects = HashMap::new();
        prepared.visit_effect_sources(&mut |effect| *effects.entry(effect.id()).or_insert(0) += 1);
        assert!(
            expected_images.len() >= 3,
            "includes a bitmap, a replayed clip mask, and painted coverage"
        );
        assert_eq!(effects, expected_effects);
        assert_eq!(effects.get(&id), Some(&2));

        for pass in 0..3 {
            let mut images = HashMap::new();
            prepared.visit_image_sources(&mut |image| *images.entry(image).or_insert(0) += 1);
            assert_eq!(images.len(), expected_images.len());
            assert!(expected_images.iter().all(|id| images.contains_key(id)));
            if pass > 0 {
                // One visit from each replayed run, plus one from the isolated layer.
                assert_eq!(images[&image.image.data.id()], 3);
            }
        }
    }
}
