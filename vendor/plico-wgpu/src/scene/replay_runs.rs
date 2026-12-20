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

pub(super) struct Projection<'a> {
    pub start: usize,
    pub commands: &'a [PaintCommand],
    cached: Option<&'a ReplayRun>,
}

// The projection identity proves that both the commands and their physical
// placement match. A regular fragment run cannot stand in for a flat range.
pub(super) fn projections<'a>(
    previous: &'a PreparedScene,
    current: &'a super::PreparedCommands,
) -> impl Iterator<Item = Projection<'a>> + 'a {
    current
        .shared_projections(&previous.flattened)
        .map(move |range| {
            let commands = &current.contiguous_tail_from(range.start)[..range.len()];
            let cached = previous
                .replay_runs
                .binary_search_by_key(&range.start, |r| r.source_command)
                .ok()
                .map(|i| &previous.replay_runs[i]);
            Projection {
                start: range.start,
                commands,
                cached,
            }
        })
}

impl Projection<'_> {
    pub fn prepare(
        self,
        renderer: &mut super::Renderer,
        size: [u32; 2],
        clip: kurbo::Rect,
    ) -> crate::Result<std::rc::Rc<PreparedScene>> {
        if let Some(run) = self.cached {
            return Ok(run.scene.clone());
        }
        renderer
            .prepare_scene_with_clip(super::SceneSource::Layer(self.commands), size, clip, None)
            .map_err(|mut error| {
                if let crate::Error::Unsupported { command, .. } = &mut error {
                    *command += self.start;
                }
                error
            })
    }
}

#[cfg(test)]
mod tests {
    use super::ReplayRunLookup;
    use crate::Renderer;
    use crate::render_fixture::{render_against, render_on_white};
    use kurbo::{Affine, Rect};
    use peniko::Color;
    use plico_renderer::Scene;
    use std::rc::Rc;

    const SIZE: [u32; 2] = [256, 256];

    #[plico_test::gpu]
    fn projected_panel_reuses_draws_and_keeps_damage_granular() {
        let (mut renderer, mut oracle) = Renderer::test_pair();
        let mut panel = fragment(0, Color::BLACK);
        panel.draw_box_shadow(
            Affine::IDENTITY,
            Rect::new(10., 10., 180., 160.),
            Color::BLACK,
            5.,
            4.,
        );
        let mut retained = None;
        for i in 0..7 {
            if i == 6 {
                panel.fill_shape(Color::WHITE, &Rect::new(0., 0., 24., 24.));
            }
            let mut scene = Scene::new();
            let x = if i < 4 { 8. } else { 24. };
            scene.append_cached_scene(panel.clone(), Affine::translate((x, 8.)));
            let left = 20. + f64::from(i);
            scene.fill_shape(Color::WHITE, &Rect::new(left, 10., left + 5., 16.));
            let prepared = renderer.prepare_scene(&scene, SIZE).unwrap();
            let actual = render_on_white(&mut renderer, &scene, SIZE, true);
            let expected = render_on_white(&mut oracle, &scene.flattened(), SIZE, false);
            assert!(actual == expected, "frame {i}");
            match i {
                2 => retained = Some(prepared.replay_runs[0].scene.clone()),
                3 => {
                    assert!(Rc::ptr_eq(
                        retained.as_ref().unwrap(),
                        &prepared.replay_runs[0].scene
                    ));
                    let damage = renderer.scene_damage_coverage(SIZE);
                    assert!(damage > 0. && damage < 0.25, "{damage}");
                }
                5 => assert!(!Rc::ptr_eq(
                    retained.as_ref().unwrap(),
                    &prepared.replay_runs[0].scene
                )),
                _ => assert!(prepared.replay_runs.is_empty(), "frame {i}"),
            }
        }
    }

    fn fragment(index: usize, color: Color) -> Scene {
        let x = (index % 32) as f64 * 4.;
        let y = (index / 32) as f64 * 4.;
        let mut scene = Scene::new();
        scene.push_clip(&Rect::new(x, y, x + 48., y + 24.));
        for offset in 0..128 {
            let x = x + f64::from(offset % 16) * 3.;
            let y = y + f64::from(offset / 16) * 3.;
            scene.fill_shape(color, &Rect::new(x, y, x + 3., y + 3.));
        }
        scene.pop_layer();
        scene
    }

    fn frame(fragments: impl IntoIterator<Item = Scene>, offset: f64) -> Scene {
        let mut scene = Scene::new();
        for fragment in fragments {
            scene.append_cached_scene(fragment, Affine::IDENTITY);
        }
        scene.fill_shape(Color::WHITE, &Rect::new(offset, 0., offset + 1., 1.));
        scene
    }

    #[plico_test::gpu]
    fn replay_runs_reuse_identity_after_reorder_and_replace_edits(mut renderer: Renderer) {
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
        let expected = render_against(&mut oracle, &reordered.flattened(), SIZE, bg);
        assert_eq!(actual, expected);
    }

    #[plico_test::gpu]
    fn clipped_grid_matches_full_replay_across_pan_zoom_and_reversal() {
        let (mut renderer, mut oracle) = Renderer::test_pair();
        let mut grid = Scene::new();
        for i in 0..512 {
            let mut item = Scene::new();
            let rect = Rect::new(0., 0., 18., 18.);
            item.draw_box_shadow(Affine::IDENTITY, rect, Color::BLACK, 3., 4.);
            let color = Color::from_rgba8(i as u8, (i / 4) as u8, 210, 255);
            item.fill_shape(color, &rect);
            grid.append_cached_scene(
                item,
                Affine::translate((f64::from(i % 32) * 24., f64::from(i / 32) * 24.)),
            );
        }
        let bg = [0.2, 0.3, 0.4, 1.];
        for (x, y, scale) in [
            (0., 0., 1.),
            (-200.5, -50., 1.25),
            (-440., -100., 1.),
            (0., 0., 1.),
        ] {
            let mut frame = Scene::new();
            frame.push_clip(&Rect::new(26., 40., 206., 180.));
            frame.append_cached_scene(
                grid.clone(),
                Affine::translate((x, y)) * Affine::scale(scale),
            );
            frame.pop_layer();
            let actual = renderer.render_scene(&frame, SIZE, bg, true).unwrap();
            let expected = render_against(&mut oracle, &frame.flattened(), SIZE, bg);
            assert!(actual == expected, "grid at {x}, {y}, scale {scale}");
        }
    }
}
