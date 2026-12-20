//! Sparse updates of independent box runs on full RGBA8 view redraws.
//! The previous CPU stream lives in pass_scratch and the GPU buffer keeps
//! the same slots. Other encodes and geometry trims invalidate this pairing.
use super::{Renderer, batch};
use crate::scene::PreparedScene;
use plico_renderer::{PaintCommand, Scene};
use std::{
    ops::Range,
    rc::{Rc, Weak},
};

const MAX_WRITES: usize = 256;
const MIN_INSTANCES: usize = 512;

pub(crate) struct Baseline {
    source: Scene,
    size: [u32; 2],
    stride: usize,
    // Delay the O(n) mapping check until a sparse edit actually needs it.
    unverified: Option<Weak<PreparedScene>>,
}

pub(crate) struct Delta {
    pub scene: Scene,
    pub ranges: Vec<Range<usize>>,
    stride: usize,
}

impl Delta {
    pub fn compatible(&self, prepared: &PreparedScene) -> bool {
        prepared.reusable_raster() && stable_stride(&self.scene, prepared) == Some(self.stride)
    }
}

impl Renderer {
    pub(crate) fn retain_instances(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        prepared: &Rc<PreparedScene>,
        verified: bool,
    ) {
        let count = self.pass_scratch.instances.len();
        let commands = &scene.commands;
        if count < MIN_INSTANCES
            || count > self.capacity
            || u64::from(size[0]) * u64::from(size[1]) <= batch::MIN_COVER_AREA as u64
            || !(commands.len() == count || commands.len() == 2 * count)
            || !independent(&commands[0])
            || !independent(&commands[commands.len() - 1])
        {
            return;
        }
        self.baseline = Some(Baseline {
            source: scene.clone(),
            size,
            stride: commands.len() / count,
            unverified: (!verified).then(|| Rc::downgrade(prepared)),
        });
    }
}

impl Baseline {
    pub fn changed(&self, scene: &Scene, size: [u32; 2]) -> Option<Delta> {
        let old = &self.source.commands;
        let new = &scene.commands;
        if size != self.size || old.len() != new.len() || self.source.shares_commands_with(scene) {
            return None;
        }
        // Probe across the stream before validating geometry or allocating
        // ranges. False positives only choose a conventional full rebuild.
        let slots = new.len() / self.stride;
        if (0..8).all(|i| {
            let start = i * slots / 8 * self.stride;
            (0..2).all(|offset| {
                let at = start + offset * self.stride;
                let group = at..at + self.stride;
                old[group.clone()] != new[group]
            })
        }) {
            return None;
        }
        if let Some(weak) = &self.unverified
            && stable_stride(&self.source, weak.upgrade()?.as_ref()) != Some(self.stride)
        {
            return None;
        }
        let mut ranges: Vec<Range<usize>> = Vec::new();
        let mut changed = 0;
        for (index, (a, b)) in old
            .chunks_exact(self.stride)
            .zip(new.chunks_exact(self.stride))
            .enumerate()
        {
            if a == b {
                continue;
            }
            changed += 1;
            if changed * self.stride > new.len() / 2 || !b.iter().all(independent) {
                return None;
            }
            if let Some(last) = ranges.last_mut()
                && last.end == index
            {
                last.end += 1;
            } else if ranges.len() >= MAX_WRITES {
                return None;
            } else {
                ranges.push(index..index + 1);
            }
        }
        if ranges.is_empty() {
            return None;
        }
        let mut patch = Scene::new();
        patch.commands.reserve(changed * self.stride);
        for range in &ranges {
            patch
                .commands
                .extend_from_slice(&new[range.start * self.stride..range.end * self.stride]);
        }
        Some(Delta {
            scene: patch,
            ranges,
            stride: self.stride,
        })
    }
}

fn independent(command: &PaintCommand) -> bool {
    use plico_renderer::PrimitiveShape;
    match command {
        PaintCommand::Fill {
            brush: peniko::Brush::Solid(_),
            shape,
            ..
        }
        | PaintCommand::Stroke {
            brush: peniko::Brush::Solid(_),
            shape,
            ..
        } => {
            shape.continuous_geometry().is_some()
                || matches!(
                    shape.primitive(),
                    Some(PrimitiveShape::Rect(_) | PrimitiveShape::RoundedRect(_))
                )
        }
        _ => false,
    }
}

// No occluders, background folding, mask state or isolated draws may
// affect slots outside a patch. Validate every merged pair with the batcher's
// own predicate. All other command streams use full preparation.
fn stable_stride(scene: &Scene, prepared: &PreparedScene) -> Option<usize> {
    let n = scene.commands.len();
    if n == 0 || prepared.draw_iter().len() != n || !scene.commands.iter().all(independent) {
        return None;
    }
    let mut stride = 1;
    let mut first = None;
    for (i, item) in prepared.draw_iter().enumerate() {
        let crate::Draw::Quad(q) = item else {
            return None;
        };
        if q.geometry != crate::QuadGeometry::AxisAligned
            || q.material
            || q.shadow_sigma != 0.
            || q.shadow_hole.is_some()
            || q.rect[2] <= 0.
            || q.rect[3] <= 0.
            || q.rect[2] * q.rect[3] >= batch::MIN_COVER_AREA
            || q.clip_radii != [0.; 4]
        {
            return None;
        }
        if i == 1 && q.border_width > 0. {
            stride = 2;
        }
        if i % stride == 0 {
            if q.border_width != 0. {
                return None;
            }
            first = Some(q);
        } else if batch::merged_border_color(first?, q).is_none() {
            return None;
        }
    }
    (n.is_multiple_of(stride)).then_some(stride)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_fixture::render_against;
    use kurbo::Rect;
    use peniko::Color;

    fn boxes(changed: impl Fn(usize) -> bool) -> Scene {
        let mut scene = Scene::new();
        for i in 0..800 {
            let x = (i % 40) as f64 * 8.;
            let y = (i / 40) as f64 * 8.;
            scene.fill_shape(
                if changed(i) {
                    Color::WHITE
                } else {
                    Color::BLACK
                },
                &Rect::new(x, y, x + 6., y + 6.),
            );
        }
        scene
    }

    #[test]
    fn sparse_ranges_preserve_order_and_bound_queue_writes() {
        let size = [320, 160];
        let old = Baseline {
            source: boxes(|_| false),
            size,
            stride: 1,
            unverified: None,
        };
        let edit = boxes(|i| i % 100 == 0 || i == 1 || i == 799);
        let delta = old.changed(&edit, size).unwrap();
        assert_eq!(
            delta.ranges,
            [
                0..2,
                100..101,
                200..201,
                300..301,
                400..401,
                500..501,
                600..601,
                700..701,
                799..800
            ]
        );
        assert_eq!(delta.scene.commands.len(), 10);
        assert!(old.changed(&edit, [321, 160]).is_none());
        assert!(old.changed(&boxes(|_| true), size).is_none());
        assert!(old.changed(&boxes(|i| i % 3 == 0), size).is_none());
    }

    #[cfg(not(feature = "recording"))]
    #[plico_test::gpu]
    fn sparse_view_matches_full_replay_and_resets_after_trim(mut renderer: Renderer) {
        let size = [320, 160];
        let bg = [0.; 4];
        let base = boxes(|_| false);
        let edit = boxes(|i| i % 100 == 0);
        let expected = render_against(&mut renderer, &edit, size, bg);
        render_against(&mut renderer, &base, size, bg);
        let surface = renderer.target.take().unwrap();
        let draw = |renderer: &mut Renderer, scene: &Scene| {
            renderer
                .render_scene_to_view(
                    scene,
                    size,
                    bg,
                    false,
                    &surface.view,
                    wgpu::TextureFormat::Rgba8Unorm,
                )
                .unwrap();
            renderer.frame_budget().upload_bytes
        };
        let stride = std::mem::size_of::<super::super::Instance>() as u64;
        assert!(draw(&mut renderer, &base) >= 800 * stride);
        assert_eq!(draw(&mut renderer, &edit), 8 * stride);
        assert!(draw(&mut renderer, &boxes(|_| true)) >= 800 * stride);
        assert!(draw(&mut renderer, &edit) >= 800 * stride);
        renderer.trim_geometry_buffers();
        assert!(draw(&mut renderer, &base) >= 800 * stride);
        assert_eq!(draw(&mut renderer, &edit), 8 * stride);
        renderer.target = Some(surface);
        assert!(renderer.read_retained_rgba().unwrap().unwrap().1 == expected);
        renderer.trim_geometry_buffers();
        assert!(renderer.baseline.is_none());
    }
}
