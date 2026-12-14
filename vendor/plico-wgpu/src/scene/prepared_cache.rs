use super::PreparedScene;
use plico_renderer::Scene;
use rustc_hash::FxHashMap;
use std::{collections::HashSet, rc::Rc};

pub(super) type PreparedKey = ([u32; 2], [u64; 4], u8);
type Index = FxHashMap<PreparedKey, Vec<Rc<PreparedScene>>>;
type Snapshots = FxHashMap<(PreparedKey, usize), Rc<PreparedScene>>;
const MAX_INDEXED_SCENES: usize = 128;

/// Keep the last successfully prepared graph. Build its subtree index only
/// when the next frame needs to search it. A bounded staging index deduplicates
/// identical subtrees within the frame being prepared.
#[derive(Default)]
pub(crate) struct PreparedCache {
    root: Option<Rc<PreparedScene>>,
    previous: Index,
    isolated: Snapshots,
    staged: Index,
    staged_count: usize,
    seen: HashSet<*const PreparedScene>,
}

impl PreparedCache {
    pub(crate) fn clear(&mut self) {
        self.root = None;
        self.previous.clear();
        self.isolated.clear();
        self.seen.clear();
        self.discard_staged();
    }

    pub(super) fn find(
        &mut self,
        key: PreparedKey,
        preferred: Option<&Rc<PreparedScene>>,
        snapshot: Option<&Scene>,
        mut matches: impl FnMut(&PreparedScene) -> bool,
    ) -> Option<Rc<PreparedScene>> {
        if let Some(scene) = preferred
            && scene.key == key
            && matches(scene)
        {
            return Some(scene.clone());
        }
        if let Some(snapshot) = snapshot
            && let Some(scene) = self.isolated(key, snapshot)
            && matches(&scene)
        {
            return Some(scene);
        }
        let mut matches = |scene: &&Rc<PreparedScene>| {
            preferred.is_none_or(|prior| !Rc::ptr_eq(prior, scene)) && matches(scene)
        };
        self.previous_candidates(key)
            .iter()
            .find(&mut matches)
            .cloned()
            .or_else(|| self.staged.get(&key)?.iter().find(matches).cloned())
    }

    pub(super) fn previous(&mut self, key: PreparedKey) -> Option<Rc<PreparedScene>> {
        self.previous_candidates(key).first().cloned()
    }

    fn previous_candidates(&mut self, key: PreparedKey) -> &[Rc<PreparedScene>] {
        // The last root is the only candidate at its preparation depth.
        // Directly replayed runs do not query the subtree index.
        if self.root.as_ref().is_some_and(|root| root.key.2 == key.2) {
            return self
                .root
                .as_ref()
                .filter(|scene| scene.key == key)
                .map_or(&[], std::slice::from_ref);
        }
        self.index_previous_subtrees();
        self.previous.get(&key).map_or(&[], Vec::as_slice)
    }

    pub(super) fn isolated(
        &mut self,
        key: PreparedKey,
        source: &Scene,
    ) -> Option<Rc<PreparedScene>> {
        self.index_previous_subtrees();
        self.isolated
            .get(&(key, source.command_storage_address()))
            .filter(|scene| scene.source.shares_commands_with(source))
            .cloned()
    }

    pub(super) fn stage(&mut self, scene: &Rc<PreparedScene>) {
        if self.staged_count < MAX_INDEXED_SCENES {
            self.staged
                .entry(scene.key)
                .or_default()
                .push(scene.clone());
            self.staged_count += 1;
        }
    }

    pub(super) fn discard_staged(&mut self) {
        self.staged.clear();
        self.staged_count = 0;
    }

    pub(super) fn publish(&mut self, root: &Rc<PreparedScene>) {
        self.discard_staged();
        if self.root.as_ref().is_some_and(|old| Rc::ptr_eq(old, root)) {
            return;
        }
        for candidates in self.previous.values_mut() {
            candidates.clear();
        }
        self.seen.clear();
        self.isolated.clear();
        self.root = Some(root.clone());
    }

    fn index_previous_subtrees(&mut self) {
        if let Some(root) = &self.root
            && self.seen.is_empty()
        {
            Self::index(root, &mut self.previous, &mut self.isolated, &mut self.seen);
            self.previous.retain(|_, candidates| !candidates.is_empty());
        }
    }

    fn index(
        scene: &Rc<PreparedScene>,
        index: &mut Index,
        isolated: &mut Snapshots,
        seen: &mut HashSet<*const PreparedScene>,
    ) {
        if seen.len() == MAX_INDEXED_SCENES || !seen.insert(Rc::as_ptr(scene)) {
            return;
        }
        index.entry(scene.key).or_default().push(scene.clone());
        if scene.isolated_snapshot {
            isolated
                .entry((scene.key, scene.source.command_storage_address()))
                .or_insert_with(|| scene.clone());
        }
        for child in scene
            .payloads
            .layers
            .iter()
            .map(|layer| &layer.scene)
            .chain(scene.replay_runs.iter().map(|run| &run.scene))
        {
            if seen.len() == MAX_INDEXED_SCENES {
                break;
            }
            Self::index(child, index, isolated, seen);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::Renderer;
    use kurbo::{Affine, Rect};
    use plico_renderer::Scene;

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn retained_filtered_layer_does_not_expand_unrelated_damage() {
        use plico_renderer::filter::{BlurEdge, GaussianBlur};

        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut oracle = pollster::block_on(Renderer::new()).unwrap();
        let size = [140, 96];
        let bg = [0.14, 0.12, 0.1, 1.];
        let clip = Rect::new(8., 8., 32., 32.);
        let mut body = Scene::new();
        body.push_layer(
            peniko::Compose::SrcOver,
            1.,
            Affine::IDENTITY,
            &clip,
            Some(GaussianBlur {
                sigma: 2.,
                edge: BlurEdge::Transparent,
            }),
        );
        body.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &clip.inset(-4.),
        );
        body.pop_layer();
        let frame = |x| {
            let mut scene = Scene::new();
            scene.push_layer(peniko::Compose::SrcOver, 0.7, Affine::IDENTITY, &clip, None);
            scene.append_cached_scene(body.clone(), Affine::IDENTITY);
            scene.pop_layer();
            scene.fill(
                peniko::Fill::NonZero,
                Affine::translate((x, 0.)),
                peniko::Color::BLACK,
                None,
                &Rect::new(0., 16., 12., 28.),
            );
            scene
        };
        for x in [84., 98., 112.] {
            let scene = frame(x);
            let actual = renderer.render_scene(&scene, size, bg, true).unwrap();
            let expected = oracle
                .render_scene(&scene.flattened(), size, bg, false)
                .unwrap();
            assert_eq!(actual, expected);
            if x > 84. {
                let coverage = renderer.scene_damage.damage_rects();
                assert!(!coverage.is_full());
                assert!(coverage.rects().iter().all(|rect| rect.x0 > clip.x1));
            }
        }
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn retained_layer_body_survives_reorder_and_invalidates_after_edit() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut oracle = pollster::block_on(Renderer::new()).unwrap();
        let size = [64, 48];
        let bg = [0.14, 0.12, 0.1, 1.];
        let clip = Rect::new(0., 0., 64., 48.);
        let body = |color, x| {
            let mut scene = Scene::new();
            for offset in [0., 4.] {
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    color,
                    None,
                    &Rect::new(x + offset, 6., x + offset + 34., 40.),
                );
            }
            scene
        };
        let frame = |children: [&Scene; 2], alpha| {
            let mut root = Scene::new();
            for child in children {
                root.push_layer(
                    peniko::Compose::SrcOver,
                    alpha,
                    Affine::IDENTITY,
                    &clip,
                    None,
                );
                root.append_cached_scene(child.clone(), Affine::IDENTITY);
                root.pop_layer();
            }
            root
        };
        let red = body(peniko::Color::from_rgb8(220, 32, 40), 4.);
        let blue = body(peniko::Color::from_rgb8(30, 70, 210), 24.);
        let root = renderer
            .prepare_scene(&frame([&red, &blue], 0.5), size)
            .unwrap();
        let layers = &root.payloads.layers;
        assert_eq!(layers.len(), 2);
        assert!(renderer.prepared_cache.seen.is_empty());
        let cached_root = renderer.prepared_cache.previous(root.key).unwrap();
        assert!(std::rc::Rc::ptr_eq(&root, &cached_root));
        assert!(renderer.prepared_cache.seen.is_empty());
        for (layer, source) in layers.iter().zip([&red, &blue]) {
            let indexed = renderer
                .prepared_cache
                .isolated(layer.scene.key, source)
                .unwrap();
            assert!(std::rc::Rc::ptr_eq(&layer.scene, &indexed));
        }
        assert_eq!(renderer.prepared_cache.seen.len(), 3);

        let render = |renderer: &mut Renderer, oracle: &mut Renderer, scene: &Scene, damage| {
            let actual = renderer.render_scene(scene, size, bg, damage).unwrap();
            oracle.trim_raster_cache();
            let expected = oracle
                .render_scene(&scene.flattened(), size, bg, false)
                .unwrap();
            assert_eq!(actual, expected);
            actual
        };
        let original = render(
            &mut renderer,
            &mut oracle,
            &frame([&red, &blue], 0.5),
            false,
        );
        let reversed = frame([&blue, &red], 0.5);
        let prepared = renderer.prepare_scene(&reversed, size).unwrap();
        assert!(renderer.prepared_cache.seen.is_empty());
        for (before, after) in layers.iter().rev().zip(&prepared.payloads.layers) {
            assert!(std::rc::Rc::ptr_eq(&before.scene, &after.scene));
        }
        let reordered = render(&mut renderer, &mut oracle, &reversed, false);
        assert_ne!(original, reordered);
        assert_eq!(renderer.batch_stats().layer_color_passes, 0);

        let mut edited = red.clone();
        edited.commands.clear();
        edited.append_scene(body(peniko::Color::WHITE, 4.), Affine::IDENTITY);
        let mut rejected = frame([&blue, &edited], 0.5);
        rejected.push_clip_layer(Affine::IDENTITY, &clip);
        assert!(renderer.prepare_scene(&rejected, size).is_err());
        assert!(renderer.prepared_cache.staged.is_empty());
        let cached_root = renderer.prepared_cache.previous(prepared.key).unwrap();
        assert!(std::rc::Rc::ptr_eq(&prepared, &cached_root));

        let changed = render(
            &mut renderer,
            &mut oracle,
            &frame([&blue, &edited], 0.5),
            true,
        );
        assert_ne!(changed, reordered);
        assert_eq!(renderer.batch_stats().layer_color_passes, 1);
    }
}
