//! Damage selection for retained draw streams, including painter scopes.
use super::{Draw, PreparedDraw, PreparedScene, QUAD_BLOCK_LEN, Rect};

impl PreparedScene {
    pub(super) fn append_damage_draws<'a>(
        &'a self,
        regions: &[[u32; 4]],
        selected: &mut Vec<Draw<'a>>,
    ) {
        use crate::renderer::{draw_intersects, rect_intersects_regions};

        let meets = |bounds: &Option<Rect>| {
            bounds.is_none_or(|bounds| rect_intersects_regions(bounds, regions))
        };
        let visible = |draw: &Draw<'_>| draw_intersects(draw, regions);
        // A newly prepared scene may be used just once. Index local draws
        // only after the same snapshot has needed damage selection twice.
        let blocks = (self.draws.len() >= 4 * QUAD_BLOCK_LEN && self.damage_visited.replace(true))
            .then(|| {
                self.damage_blocks
                    .get_or_init(|| self.build_damage_blocks())
                    .as_ref()
            });
        let leading = self.payloads.quads.leading_len();
        if let Some((root, len)) = &self.payloads.quads.leading {
            for (quads, bounds) in root.quads[..*len].chunks(QUAD_BLOCK_LEN).zip(&root.bounds) {
                if meets(bounds) {
                    selected.extend(quads.iter().map(Draw::Quad).filter(visible));
                }
            }
        }

        let mut start = 0;
        let mut inserted = 0;
        // A run's start indexes the combined stream. Convert it once to a
        // point between local draws, keeping masks and painter order intact.
        for run in &self.replay_runs {
            let end = run.start - leading - inserted;
            self.append_local_damage(start..end, blocks, regions, selected);
            if meets(&run.bounds) {
                run.scene.append_damage_draws(regions, selected);
            }
            start = end;
            inserted = run.inserted;
        }
        self.append_local_damage(start..self.draws.len(), blocks, regions, selected);
    }

    fn build_damage_blocks(&self) -> Box<[Option<Rect>]> {
        self.draws
            .chunks(QUAD_BLOCK_LEN)
            .map(|draws| {
                let (bounds, remaining) = self.shared_clip_quad_prefix(draws);
                self.mixed_damage_bounds(bounds, remaining)
            })
            .collect()
    }

    fn shared_clip_quad_prefix<'a>(&self, draws: &'a [PreparedDraw]) -> (Rect, &'a [PreparedDraw]) {
        let Some(PreparedDraw::Quad(first)) = draws.first() else {
            return (Rect::ZERO, draws);
        };
        let clip = self.payloads.quads[*first].clip;
        let clip_rect = clip.map(|clip| super::device_rect(clip).inflate(1., 1.));
        if clip_rect.is_some_and(|rect| !rect.is_finite()) {
            return (Rect::ZERO, draws);
        }
        let mut prefix = 0;
        let mut left = f32::INFINITY;
        let mut top = f32::INFINITY;
        let mut right = f32::NEG_INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        for draw in draws {
            let PreparedDraw::Quad(slot) = *draw else {
                break;
            };
            let quad = &self.payloads.quads[slot];
            if quad.clip != clip {
                break;
            }
            let [x, y, width, height] = quad.rect;
            let [end_x, end_y] = [x + width, y + height];
            if ![x, y, end_x, end_y].iter().all(|v| v.is_finite()) {
                break;
            }
            left = left.min(x);
            top = top.min(y);
            right = right.max(end_x);
            bottom = bottom.max(end_y);
            prefix += 1;
        }
        if prefix == 0 {
            return (Rect::ZERO, draws);
        }
        // One shared clip can be applied to the union. Keep the same device
        // extents and one-pixel AA margin as individual damage tests.
        let union = Rect::new(left.into(), top.into(), right.into(), bottom.into()).inflate(1., 1.);
        let bounds = clip_rect.map_or(union, |clip| union.intersect(clip));
        (bounds, &draws[prefix..])
    }

    fn mixed_damage_bounds(&self, bounds: Rect, draws: &[PreparedDraw]) -> Option<Rect> {
        draws.iter().try_fold(bounds, |union, draw| {
            let bounds = crate::renderer::draw_damage_bounds(&self.draw_for(draw))?;
            if !bounds.is_finite() {
                return None;
            }
            if bounds.width() <= 0. || bounds.height() <= 0. {
                return Some(union);
            }
            Some(if union.is_zero_area() {
                bounds
            } else {
                union.union(bounds)
            })
        })
    }

    fn append_local_damage<'a>(
        &'a self,
        range: std::ops::Range<usize>,
        blocks: Option<&[Option<Rect>]>,
        regions: &[[u32; 4]],
        selected: &mut Vec<Draw<'a>>,
    ) {
        use crate::renderer::{draw_intersects, rect_intersects_regions};

        let mut append = |draws: &[PreparedDraw]| {
            selected.extend(
                draws
                    .iter()
                    .map(|draw| self.draw_for(draw))
                    .filter(|draw| draw_intersects(draw, regions)),
            );
        };
        let Some(blocks) = blocks else {
            append(&self.draws[range]);
            return;
        };
        let mut start = range.start;
        while start < range.end {
            let block = start / QUAD_BLOCK_LEN;
            let end = ((block + 1) * QUAD_BLOCK_LEN).min(range.end);
            if blocks[block].is_none_or(|bounds| rect_intersects_regions(bounds, regions)) {
                append(&self.draws[start..end]);
            }
            start = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Renderer;
    use kurbo::Affine;
    use peniko::{Color, Fill};
    use plico_renderer::Scene;

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn damage_blocks_match_scan_for_shared_and_mixed_clips() {
        for mixed_clips in [false, true] {
            check_damage_blocks(mixed_clips);
        }
    }

    fn check_damage_blocks(mixed_clips: bool) {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut scene = Scene::new();
        scene.push_clip_layer(Affine::IDENTITY, &Rect::new(0., 0., 2048., 4096.));
        for row in 0..256 {
            for col in 0..128 {
                let x = f64::from(col) * 16.;
                let y = f64::from(row) * 16.;
                let distinct_clip = mixed_clips && col % 64 == 63;
                if distinct_clip {
                    scene.push_clip_layer(Affine::IDENTITY, &Rect::new(x, y, x + 12., y + 11.));
                }
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgb8(88, 145, 193),
                    None,
                    &Rect::new(x, y, x + 12., y + 12.),
                );
                if distinct_clip {
                    scene.pop_layer();
                }
            }
        }
        scene.pop_layer();
        let prepared = renderer.prepare_scene(&scene, [2048, 4096]).unwrap();
        let blocks = prepared.build_damage_blocks();
        assert_eq!(blocks.len(), 512);
        for (current, draws) in blocks.iter().zip(prepared.draws.chunks(QUAD_BLOCK_LEN)) {
            let baseline = prepared.mixed_damage_bounds(Rect::ZERO, draws);
            match (current, baseline) {
                (Some(a), Some(b)) if !b.is_zero_area() => assert_eq!(a.union(b), *a),
                (Some(_), None) => panic!("index omitted a painter-state command"),
                _ => {}
            }
        }

        for frame in 0..256 {
            let y = frame * 16;
            let regions = [[65, y, 72, 12], [1050, 4080 - y, 72, 12]];
            let select = |index: Option<&[Option<Rect>]>| {
                let mut draws = Vec::new();
                prepared.append_local_damage(0..prepared.draws.len(), index, &regions, &mut draws);
                draws.len()
            };
            assert_eq!(select(Some(&blocks)), select(None));
        }
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn retained_damage_index_preserves_pixels_and_reuses_snapshot() {
        let size = [336, 240];
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut body = Scene::new();
        body.push_clip_layer(Affine::IDENTITY, &Rect::new(8., 8., 328., 232.));
        for row in 0..32 {
            for col in 0..64 {
                let x = f64::from(col) * 5.;
                let y = f64::from(row) * 6.5;
                body.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgb8(84, 128, 171),
                    None,
                    &Rect::new(x, y, x + 3., y + 4.),
                );
            }
        }
        body.pop_layer();
        let frames: Vec<_> = (0..8)
            .map(|frame| {
                let x = 44. + f64::from(frame) * 22.;
                let y = 34. + f64::from(frame % 6) * 31.;
                let mut scene = Scene::new();
                scene.append_cached_scene(body.clone(), Affine::IDENTITY);
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgba8(234, 131, 61, 185),
                    None,
                    &Rect::new(x, y, x + 12., y + 11.),
                );
                scene
            })
            .collect();
        let first = renderer.prepare_scene(&frames[0], size).unwrap();
        let retained = first.replay_runs[0].scene.clone();
        assert_eq!(retained.draws.len(), 2048);

        let mut oracle = pollster::block_on(Renderer::new()).unwrap();
        for indexed in [false, true] {
            renderer.invalidate_scene_damage();
            for frame in &frames {
                retained.damage_visited.set(indexed);
                let actual = renderer.render_scene(frame, size, [1.; 4], true).unwrap();
                let expected = oracle.render_scene(frame, size, [1.; 4], false).unwrap();
                assert_eq!(actual, expected, "indexed={indexed}");
            }
        }
        assert!(retained.damage_blocks.get().is_some());

        let last = renderer
            .prepare_scene(frames.last().unwrap(), size)
            .unwrap();
        assert!(std::rc::Rc::ptr_eq(&retained, &last.replay_runs[0].scene));
        assert!(retained.damage_visited.get());
    }
}
