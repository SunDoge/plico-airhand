use crate::byte_lru::ByteLru;
use kurbo::Affine;
use peniko::{Brush, Color};
use plico_renderer::PaintCommand;
use resvg::tiny_skia as sk;
use std::rc::Rc;

const COVERAGE_LIMIT: usize = 2 * 1024 * 1024;
const MAX_COVERAGE_ENTRY: usize = COVERAGE_LIMIT / 4;

// This cache keeps the alpha bytes from the actual white RGBA raster, before
// the gradient colors it. A restored raster uses the same byte rounding.
struct Coverage {
    command: PaintCommand,
    mask: Rc<sk::Mask>,
}

pub(super) enum CoverageLookup {
    Uncached,
    Remember(u64),
    Cached(Rc<sk::Mask>),
}

pub(super) struct GradientCoverageCache(ByteLru<u64, Option<Coverage>>);

impl Default for GradientCoverageCache {
    fn default() -> Self {
        Self(ByteLru::sparse(64))
    }
}

impl GradientCoverageCache {
    pub(super) fn bytes(&self) -> usize {
        self.0.stats().1
    }

    pub(super) fn lookup(
        &mut self,
        key: u64,
        command: &PaintCommand,
        size: [u32; 2],
    ) -> CoverageLookup {
        if size[0] as usize * size[1] as usize > MAX_COVERAGE_ENTRY {
            return CoverageLookup::Uncached;
        }
        let Some(cached) = self.0.get(&key) else {
            // Store pixels only once a different paint asks for this mask.
            self.0.put(key, None, 0, COVERAGE_LIMIT);
            return CoverageLookup::Uncached;
        };
        if let Some(cached) = cached
            && [cached.mask.width(), cached.mask.height()] == size
            && same_geometry(&cached.command, command, PartialEq::eq)
        {
            CoverageLookup::Cached(cached.mask.clone())
        } else {
            CoverageLookup::Remember(key)
        }
    }

    pub(super) fn remember(&mut self, key: u64, command: &PaintCommand, mask: Rc<sk::Mask>) {
        let bytes = mask.data().len();
        if bytes > MAX_COVERAGE_ENTRY {
            return;
        }
        self.0.put(
            key,
            Some(Coverage {
                command: without_brush(command),
                mask,
            }),
            bytes,
            COVERAGE_LIMIT,
        );
    }
}

fn without_brush(command: &PaintCommand) -> PaintCommand {
    let mut geometry = command.clone();
    if let PaintCommand::Fill {
        brush,
        brush_transform,
        ..
    }
    | PaintCommand::Stroke {
        brush,
        brush_transform,
        ..
    } = &mut geometry
    {
        *brush = Brush::Solid(Color::WHITE);
        *brush_transform = None;
    }
    geometry
}

pub(crate) fn same_geometry(
    a: &PaintCommand,
    b: &PaintCommand,
    same_transform: impl Fn(&Affine, &Affine) -> bool,
) -> bool {
    match (a, b) {
        (
            PaintCommand::Fill {
                fill,
                transform,
                shape,
                ..
            },
            PaintCommand::Fill {
                fill: other_fill,
                transform: other_transform,
                shape: other_shape,
                ..
            },
        ) => {
            fill == other_fill && same_transform(transform, other_transform) && shape == other_shape
        }
        (
            PaintCommand::Stroke {
                style,
                transform,
                shape,
                ..
            },
            PaintCommand::Stroke {
                style: other_style,
                transform: other_transform,
                shape: other_shape,
                ..
            },
        ) => {
            style == other_style
                && same_transform(transform, other_transform)
                && shape == other_shape
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use kurbo::{BezPath, Point, Stroke};
    use peniko::{Color, Gradient};

    const VIEWPORT: Rect = Rect::new(0., 0., 180., 140.);

    fn outline() -> BezPath {
        let mut path = BezPath::new();
        for i in 0..256 {
            let theta = f64::from(i) * std::f64::consts::TAU / 256.;
            let radius = if i % 2 == 0 { 48. } else { 44. };
            let point = Point::new(82. + theta.cos() * radius, 69. + theta.sin() * radius);
            if i == 0 {
                path.move_to(point);
            } else {
                path.line_to(point);
            }
        }
        path.close_path();
        path
    }

    fn commands(mode: &str) -> Vec<PaintCommand> {
        let mut scene = plico_renderer::Scene::new();
        let path = outline();
        let stroke = Stroke::new(3.5).with_dashes(0.5, [3., 2.]);
        for i in 0..48 {
            let color = Color::from_rgba8(40 + i, 140, 220, 172);
            let gradient = Gradient::new_linear((26., 0.), (140., 0.))
                .with_stops([color, Color::from_rgba8(120, 102, 207, 215)]);
            let transform = if mode == "moving" {
                Affine::translate((f64::from(i) / 64., 0.))
            } else {
                Affine::IDENTITY
            };
            if mode == "fill" {
                scene.fill(Fill::EvenOdd, transform, &gradient, None, &path);
            } else {
                scene.stroke(&stroke, transform, &gradient, None, &path);
            }
        }
        scene.commands.iter().cloned().collect()
    }

    #[test]
    fn changed_gradient_reuses_exact_fill_and_stroke_coverage() {
        for mode in ["fill", "stroke", "moving"] {
            let commands = commands(mode);
            let mut warm = PathCache::default();
            for command in commands.iter().step_by(7) {
                let (actual, actual_bounds) =
                    warm.raster_clipped(command, VIEWPORT).unwrap().unwrap();
                let (expected, expected_bounds) = PathCache::default()
                    .raster_clipped(command, VIEWPORT)
                    .unwrap()
                    .unwrap();
                assert_eq!(actual_bounds, expected_bounds);
                assert_eq!(actual.data.data(), expected.data.data());
            }
            let colors = warm.stats().0;
            let (entries, bytes) = warm.gradient_coverage.0.stats();
            if mode == "moving" {
                assert_eq!((entries, bytes), (colors, 0));
            } else {
                assert_eq!(entries, 1);
                assert!(bytes > 0);
            }
        }
    }
}
