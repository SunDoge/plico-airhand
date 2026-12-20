//! Partition damage history at independent retained scene boundaries. No GPU
//! binding is cached here. Overlapping fragments replay in painter order with
//! current atlas slots, even when their own source did not change.
use super::{Affine, DrawSource, PaintCommand, PreparedScene, Renderer, Result, Scene};
use plico_renderer::damage::{DamageRects, SceneDamageTracker};
use std::rc::Rc;

// Bound per-frame metadata and avoid partitioning small command streams.
const MAX_PARTS: usize = 128;
const MIN_COMMANDS: usize = 512;

pub(crate) struct Frame {
    size: [u32; 2],
    background: [f32; 4],
    parts: Vec<Part>,
    pub(super) coverage: f64,
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    paragraph_generation: Option<u64>,
}

struct Part {
    source: Scene,
    transform: Affine,
    prepared: Rc<PreparedScene>,
    // Static fragments never need per-command history.
    history: Option<Box<SceneDamageTracker>>,
}

impl Part {
    fn update(&mut self, next: Rc<PreparedScene>, size: [u32; 2], rects: &mut Vec<[u32; 4]>) {
        let tracker = self.history.get_or_insert_with(|| {
            let mut tracker = Box::<SceneDamageTracker>::default();
            tracker.set_multi_rect_damage(true);
            self.prepared.update_damage(&mut tracker, size);
            tracker
        });
        next.update_damage(tracker, size);
        if let Some(changes) = tracker.damage_rects().scissors() {
            rects.extend(changes);
        } else {
            rects.push([0, 0, size[0], size[1]]);
        }
        self.prepared = next;
    }
}

impl Renderer {
    // None delegates to normal scene planning. The retained target and its
    // history must advance together, including after an aborted submission.
    pub(super) fn render_fragments(
        &mut self,
        root: &Scene,
        size: [u32; 2],
        background: [f32; 4],
        destination: &wgpu::TextureView,
        format: wgpu::TextureFormat,
    ) -> Result<Option<bool>> {
        let len = root.commands.len();
        if !(2..=MAX_PARTS).contains(&len)
            || !matches!(root.commands[0], PaintCommand::Fragment { .. })
            || !root.shares_commands_with(&root.clone().with_text_motion(kurbo::Vec2::ZERO))
        {
            return Ok(None);
        }
        let previous = self
            .fragments
            .take()
            .filter(|p| p.size == size && p.background == background && p.parts.len() == len);
        let mut sources = Vec::with_capacity(len);
        let mut hits = 0;
        let mut count = 0;
        for (i, cmd) in root.commands.iter().enumerate() {
            let PaintCommand::Fragment { scene, transform } = cmd else {
                return Ok(None);
            };

            count += scene.commands.len();
            let cached = previous.as_ref().is_some_and(|frame| {
                let p = &frame.parts[i];
                p.transform == *transform && scene.shares_commands_with(&p.source)
            });
            hits += usize::from(cached);
            sources.push((scene, *transform, cached));
        }
        if count < MIN_COMMANDS || (previous.is_some() && hits * 2 < len) {
            return Ok(None);
        }
        self.validate_frame(0, size, background, 0.)?;
        let mut rects = Vec::new();
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        if let Some(frame) = &previous {
            let generation = self.paragraph_generation();
            if frame.paragraph_generation != generation {
                return Ok(None);
            }
        }
        let cold = previous.is_none();
        let mut parts = previous.map_or_else(|| Vec::with_capacity(len), |p| p.parts);
        for (i, (source, transform, cached)) in sources.into_iter().enumerate() {
            if cached {
                continue;
            }
            if source.has_nonlocal_effects() {
                return Ok(None);
            }
            let mut placed;
            let projected = if transform == Affine::IDENTITY {
                source
            } else {
                placed = Scene::new();
                placed.append_cached_scene(source.clone(), transform);
                &placed
            };
            let part = self.prepare_scene(projected, size)?;
            if !part.reusable_raster() {
                return Ok(None);
            }
            if cold {
                parts.push(Part {
                    source: source.clone(),
                    transform,
                    prepared: part,
                    history: None,
                });
            } else {
                parts[i].source = source.clone();
                parts[i].transform = transform;
                parts[i].update(part, size, &mut rects);
            }
        }
        let damage = DamageRects::merge_scissors(size, &[&rects]);
        let coverage = if cold {
            1.
        } else {
            damage.coverage(size[0], size[1])
        };
        let regions = if coverage >= 0.5 {
            None
        } else {
            damage.scissors()
        };
        let frame = Frame {
            size,
            background,
            parts,
            coverage,
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            paragraph_generation: self.paragraph_generation(),
        };
        if regions.as_ref().is_some_and(Vec::is_empty) {
            self.fragments = Some(frame);
            return Ok(Some(false));
        }
        // Discard entire disjoint fragments before visiting individual draws.
        let mut draws = Vec::new();
        for part in &frame.parts {
            let part = &part.prepared;
            if let Some(regions) = &regions {
                if part
                    .content_bounds()
                    .is_some_and(|r| crate::renderer::rect_intersects_regions(r, regions))
                {
                    part.append_damage_draws(regions, &mut draws);
                }
            } else {
                draws.extend(part.draw_iter());
            }
        }
        self.invalidate_scene_damage();
        let encoder = self.encode_frame_regions(
            DrawSource::Borrowed(&draws),
            size,
            background,
            0.,
            regions.as_deref(),
        )?;
        self.submit_to_view(encoder, destination, format)?;
        self.fragments = Some(frame);
        Ok(Some(true))
    }
}

#[cfg(all(test, feature = "system-text", not(feature = "recording")))]
mod tests {
    use crate::render_fixture::render_against;
    mod target {
        use crate as plico_wgpu;
        include!("../../tests/support/target_fixture.rs");
    }
    use super::super::replay_fixture::{image, label, layer};
    use super::*;

    #[plico_test::gpu]
    fn overlapping_resources_invalidate_independently() {
        let (mut renderer, mut oracle) = Renderer::test_pair();
        let size = [320, 160];
        let bg = [0.1, 0.2, 0.3, 1.];
        let surface = target::color_target(
            &renderer.external_gpu_context().device,
            "fragments",
            size,
            wgpu::TextureFormat::Rgba8Unorm,
        )
        .create_view(&Default::default());
        let mut sources = [image([255, 0, 0, 255]), label("Long label"), layer(0.5)];
        let mut offset = Affine::IDENTITY;
        for step in 0..8 {
            let changed = match step {
                1 => {
                    sources[1] = label("B");
                    Some(1)
                }
                2 => {
                    sources[0] = image([0, 255, 0, 255]);
                    Some(0)
                }
                3 => {
                    sources[2] = layer(0.25);
                    Some(2)
                }
                4 => {
                    offset = Affine::translate((32., 20.));
                    Some(0)
                }
                6 => {
                    renderer.trim_frame_target();
                    None
                }
                7 => {
                    sources = [image([0, 0, 255, 255]), label("Other"), layer(0.75)];
                    None
                }
                _ => None,
            };
            let mut root = Scene::new();
            for (i, source) in sources.iter().enumerate() {
                root.append_cached_scene(
                    source.clone(),
                    if i == 0 { offset } else { Affine::IDENTITY },
                );
            }
            let old: Vec<_> = renderer
                .fragments
                .iter()
                .flat_map(|f| f.parts.iter().map(|p| p.prepared.clone()))
                .collect();
            let rendered = renderer
                .render_scene_to_view(
                    &root,
                    size,
                    bg,
                    true,
                    &surface,
                    wgpu::TextureFormat::Rgba8Unorm,
                )
                .unwrap();
            assert_eq!(rendered, step != 5);
            let pixels = renderer.read_retained_rgba().unwrap().unwrap().1;
            let expected = render_against(&mut oracle, &root.flattened(), size, bg);
            assert!(pixels == expected, "mismatch at step {step}");
            if step == 7 {
                assert!(renderer.fragments.is_none());
                continue;
            }
            let frame = renderer
                .fragments
                .as_ref()
                .unwrap_or_else(|| panic!("no frame at {step}"));
            for (i, prior) in old.iter().enumerate() {
                assert_eq!(
                    Rc::ptr_eq(prior, &frame.parts[i].prepared),
                    changed != Some(i)
                );
            }
        }
    }
}
