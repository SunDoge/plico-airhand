use super::{PreparedScene, ReplayRun};
use plico_renderer::{PaintCommand, Scene};
use rustc_hash::FxHashMap;

pub(super) struct ReplayRunLookup<'a> {
    previous: Option<&'a PreparedScene>,
    by_identity: Option<FxHashMap<usize, &'a ReplayRun>>,
}

impl<'a> ReplayRunLookup<'a> {
    pub(super) fn new(previous: Option<&'a PreparedScene>) -> Self {
        Self {
            previous,
            by_identity: None,
        }
    }

    pub(super) fn find(&mut self, position: usize, source: &Scene) -> Option<&'a ReplayRun> {
        let previous = self.previous?;
        let runs = &previous.replay_runs;
        let source_of = |run: &ReplayRun| match previous.flattened.get(run.source_command) {
            Some(PaintCommand::Fragment { scene, .. }) => Some(scene),
            _ => None,
        };
        let shares_source = |run: &&ReplayRun| {
            source_of(run).is_some_and(|prior| prior.shares_commands_with(source))
        };
        // Most frames keep painter order. Only index large lists when the
        // edited frame can no longer reuse a run at its previous position.
        if let Some(run) = runs.get(position).filter(shares_source) {
            return Some(run);
        }
        if runs.len() < 32 {
            return runs.iter().find(shares_source);
        }

        let index = self.by_identity.get_or_insert_with(|| {
            let mut index = FxHashMap::with_capacity_and_hasher(runs.len(), Default::default());
            for run in runs {
                if let Some(scene) = source_of(run) {
                    index.entry(scene.command_storage_address()).or_insert(run);
                }
            }
            index
        });
        index
            .get(&source.command_storage_address())
            .copied()
            .filter(shares_source)
    }
}

#[cfg(test)]
mod tests {
    use super::ReplayRunLookup;
    use crate::Renderer;
    use kurbo::{Affine, Rect};
    use peniko::{Color, Fill};
    use plico_renderer::Scene;
    use std::rc::Rc;

    const SIZE: [u32; 2] = [256, 256];

    fn fragment(index: usize, color: Color) -> Scene {
        let x = (index % 32) as f64 * 4.;
        let y = (index / 32) as f64 * 4.;
        let mut scene = Scene::new();
        scene.push_clip_layer(Affine::IDENTITY, &Rect::new(x, y, x + 48., y + 24.));
        for offset in 0..128 {
            let x = x + f64::from(offset % 16) * 3.;
            let y = y + f64::from(offset / 16) * 3.;
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                color,
                None,
                &Rect::new(x, y, x + 3., y + 3.),
            );
        }
        scene.pop_layer();
        scene
    }

    fn frame(fragments: impl IntoIterator<Item = Scene>, offset: f64) -> Scene {
        let mut scene = Scene::new();
        for fragment in fragments {
            scene.append_cached_scene(fragment, Affine::IDENTITY);
        }
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(offset, 0., offset + 1., 1.),
        );
        scene
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn replay_runs_reuse_identity_after_reorder_and_replace_edits() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let fragments: Vec<_> = (0..136)
            .map(|index| fragment(index, Color::BLACK))
            .collect();
        // Warm the cache with the same commands in independently built storage.
        let equal_fragment = fragment(8, Color::BLACK);
        let warm = renderer
            .prepare_scene(&frame([equal_fragment.clone()], 0.), SIZE)
            .unwrap();
        let previous = renderer
            .prepare_scene(&frame(fragments.iter().cloned(), 0.), SIZE)
            .unwrap();
        assert_eq!(previous.replay_runs.len(), fragments.len());
        assert!(Rc::ptr_eq(
            &previous.replay_runs[8].scene,
            &warm.replay_runs[0].scene,
        ));
        assert!(!equal_fragment.shares_commands_with(&fragments[8]));
        let mut previous_runs = ReplayRunLookup::new(Some(&previous));
        for position in [8, 0] {
            let run = previous_runs.find(position, &fragments[8]).unwrap();
            assert!(Rc::ptr_eq(&run.scene, &warm.replay_runs[0].scene));
        }
        let replacement = fragment(15, Color::WHITE);
        let reordered = frame(
            std::iter::once(fragments[8].clone()).chain(fragments.iter().enumerate().rev().map(
                |(index, fragment)| {
                    if index == 15 {
                        replacement.clone()
                    } else {
                        fragment.clone()
                    }
                },
            )),
            1.,
        );
        let prepared = renderer.prepare_scene(&reordered, SIZE).unwrap();
        assert_eq!(prepared.replay_runs.len(), fragments.len() + 1);
        assert!(Rc::ptr_eq(
            &prepared.replay_runs[0].scene,
            &previous.replay_runs[8].scene,
        ));
        for (index, run) in prepared.replay_runs[1..].iter().rev().enumerate() {
            let old = &previous.replay_runs[index].scene;
            if index == 15 {
                assert!(!Rc::ptr_eq(&run.scene, old));
                assert!(run.scene.source.shares_commands_with(&replacement));
            } else {
                assert!(Rc::ptr_eq(&run.scene, old), "fragment {index}");
            }
        }
        let bg = [0.2, 0.3, 0.4, 1.];
        let actual = renderer.render_scene(&reordered, SIZE, bg, true).unwrap();
        let mut oracle = pollster::block_on(Renderer::new()).unwrap();
        let expected = oracle
            .render_scene(&reordered.flattened(), SIZE, bg, false)
            .unwrap();
        assert_eq!(actual, expected);
    }
}
