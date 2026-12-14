use kurbo::{Affine, Point, Rect, Vec2};
use peniko::{Brush, Extend, GradientKind, InterpolationAlphaSpace, color};
use plico_renderer::PaintCommand;

fn gradient_brush(command: &PaintCommand) -> Option<(&peniko::Gradient, Option<Affine>)> {
    match command {
        PaintCommand::Fill {
            brush: Brush::Gradient(gradient),
            brush_transform,
            ..
        }
        | PaintCommand::Stroke {
            brush: Brush::Gradient(gradient),
            brush_transform,
            ..
        } => Some((gradient, *brush_transform)),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct PathGradient {
    pub(crate) colors: [[f32; 4]; 4],
    pub(crate) parameters: [f32; 4],
    pub(crate) mode: f32,
    pub(crate) stops: [f32; 4],
}

pub(super) struct AnimatedGradient {
    colors: [[f32; 4]; 4],
    parameter: GradientParameter,
    stops: [f32; 4],
    mode: f32,
}

impl AnimatedGradient {
    pub(super) fn uses_gradient(command: &PaintCommand) -> bool {
        gradient_brush(command).is_some()
    }

    // Translation changes placement and may change the mask's pixel phase.
    // Only a change to the brush can start GPU paint, so ordinary scrolling
    // with a fixed brush keeps its cached color image.
    pub(super) fn tracks_recolor(
        current: &PaintCommand,
        previous: &PaintCommand,
        already_on_gpu: bool,
    ) -> bool {
        let Some(paint) = gradient_brush(current) else {
            return false;
        };
        if !already_on_gpu && gradient_brush(previous) == Some(paint) {
            return false;
        }
        crate::path::same_raster_geometry(current, previous, |a, b| {
            a.as_coeffs()[..4] == b.as_coeffs()[..4]
        })
    }

    pub(super) fn new(command: &PaintCommand, viewport: Rect) -> Option<Self> {
        let (transform, brush_transform, brush) = match command {
            PaintCommand::Fill {
                transform,
                brush_transform,
                brush,
                ..
            }
            | PaintCommand::Stroke {
                transform,
                brush_transform,
                brush,
                ..
            } => (
                *transform,
                brush_transform.unwrap_or(Affine::IDENTITY),
                brush,
            ),
            _ => return None,
        };
        let Brush::Gradient(gradient) = brush else {
            return None;
        };
        let stops = &gradient.stops[..];
        if !(2..=4).contains(&stops.len())
            || gradient.interpolation_cs != color::ColorSpaceTag::Srgb
            || stops.iter().any(|stop| {
                !stop.color.flags.missing().is_empty()
                    || !(0. ..=1.).contains(&stop.offset)
                    || stop.color.components.iter().any(|v| !v.is_finite())
            })
            || stops
                .windows(2)
                .any(|pair| pair[1].offset - pair[0].offset < 0.125)
            || !transform.is_finite()
            || !brush_transform.is_finite()
            || !brush_transform.determinant().is_finite()
            || brush_transform.determinant().abs() < 1e-12
        {
            return None;
        }
        let mut colors = [[0.; 4]; 4];
        let mut offsets = [0.; 4];
        for (index, stop) in stops.iter().enumerate() {
            let rgba = stop.color.to_alpha_color::<color::Srgb>().components;
            if rgba.iter().any(|v| !(0. ..=1.).contains(v)) {
                return None;
            }
            colors[index] = rgba;
            offsets[index] = stop.offset;
        }
        let parameter = GradientParameter::new(gradient.kind, transform * brush_transform)?;
        let first = colors[0];
        let last = colors[stops.len() - 1];
        // A wrapped t can round to either side of the seam on the GPU.
        if (gradient.extend == Extend::Repeat
            || matches!(parameter, GradientParameter::Sweep { .. }))
            && first != last
            && (first[3] != 0. || last[3] != 0.)
        {
            return None;
        }
        let mode = stops.len() - 2
            + 4 * usize::from(
                gradient.interpolation_alpha_space == InterpolationAlphaSpace::Premultiplied,
            )
            + 8 * usize::from(gradient.extend == Extend::Reflect)
            + 64 * usize::from(gradient.extend == Extend::Repeat)
            + parameter.geometry_mode();
        parameter.safe_for_viewport(viewport).then_some(Self {
            colors,
            parameter,
            stops: offsets,
            mode: -(mode as f32 + 1.),
        })
    }

    pub(super) fn at(&self, bounds: Rect) -> PathGradient {
        let [x, y, z] = self.parameter.for_origin(bounds.origin());
        PathGradient {
            colors: self.colors,
            parameters: [x as f32, y as f32, z as f32, self.stops[1]],
            mode: self.mode,
            stops: self.stops,
        }
    }

    pub(super) fn coverage_command(command: &PaintCommand) -> PaintCommand {
        let mut command = command.clone();
        if let PaintCommand::Fill {
            brush,
            brush_transform,
            ..
        }
        | PaintCommand::Stroke {
            brush,
            brush_transform,
            ..
        } = &mut command
        {
            *brush = Brush::Solid(peniko::Color::WHITE);
            *brush_transform = None;
        }
        command
    }
}

enum GradientParameter {
    Linear {
        inverse: Affine,
        start: Point,
        delta: Vec2,
        step: Vec2,
        squared_length: f64,
    },
    Radial {
        center: Point,
        inverse_radius: f64,
    },
    Sweep {
        center: Point,
        rotation: f64,
        reverse: bool,
    },
}

impl GradientParameter {
    fn new(kind: GradientKind, transform: Affine) -> Option<Self> {
        let inverse = transform.inverse();
        let [a, b, c, d, _, _] = inverse.as_coeffs();
        let x = Vec2::new(a, b);
        let y = Vec2::new(c, d);
        match kind {
            GradientKind::Linear(line) => {
                let delta = line.end - line.start;
                let squared_length = delta.hypot2();
                if !squared_length.is_finite() || squared_length <= 1e-12 || !line.start.is_finite()
                {
                    return None;
                }
                Some(Self::Linear {
                    inverse,
                    start: line.start,
                    delta,
                    step: Vec2::new(x.dot(delta), y.dot(delta)) / squared_length,
                    squared_length,
                })
            }
            GradientKind::Radial(radial)
                if radial.start_center == radial.end_center
                    && radial.start_radius == 0.
                    && radial.end_radius > 0.
                    && radial.end_radius <= 1e7
                    && radial.end_center.is_finite()
                    && radial.end_center.x.abs() <= 1e7
                    && radial.end_center.y.abs() <= 1e7 =>
            {
                // Preserve circles under translation, rotation, reflection and
                // uniform scale. Elliptical and two-center brushes use the CPU.
                Some(Self::Radial {
                    center: transform * radial.end_center,
                    inverse_radius: uniform_scale(x, y)? / f64::from(radial.end_radius),
                })
            }
            GradientKind::Sweep(sweep)
                if sweep.start_angle == 0.
                    && sweep.end_angle == std::f32::consts::TAU
                    && sweep.center.is_finite()
                    && sweep.center.x.abs() <= 1e7
                    && sweep.center.y.abs() <= 1e7 =>
            {
                uniform_scale(x, y)?;
                Some(Self::Sweep {
                    center: transform * sweep.center,
                    rotation: b.atan2(a),
                    reverse: inverse.determinant() < 0.,
                })
            }
            _ => None,
        }
    }

    fn geometry_mode(&self) -> usize {
        match self {
            Self::Linear { .. } => 0,
            Self::Radial { .. } => 16,
            Self::Sweep { reverse, .. } => 32 + 16 * usize::from(*reverse),
        }
    }

    fn for_origin(&self, origin: Point) -> [f64; 3] {
        match *self {
            Self::Linear {
                inverse,
                start,
                delta,
                step,
                squared_length,
            } => [
                step.x,
                step.y,
                (inverse * origin - start).dot(delta) / squared_length,
            ],
            Self::Radial {
                center,
                inverse_radius,
            } => [center.x - origin.x, center.y - origin.y, inverse_radius],
            Self::Sweep {
                center, rotation, ..
            } => [center.x - origin.x, center.y - origin.y, rotation],
        }
    }

    fn safe_for_viewport(&self, viewport: Rect) -> bool {
        // Bound the screen-space, single-precision shader arithmetic.
        let corners = [
            Point::new(viewport.x0, viewport.y0),
            Point::new(viewport.x1, viewport.y0),
            Point::new(viewport.x0, viewport.y1),
            Point::new(viewport.x1, viewport.y1),
        ];
        match *self {
            Self::Linear { step, .. } => {
                step.x.abs() <= 16.
                    && step.y.abs() <= 16.
                    && corners
                        .into_iter()
                        .all(|point| self.for_origin(point)[2].abs() < 128.)
            }
            Self::Radial {
                center,
                inverse_radius,
            } => {
                inverse_radius > 0.
                    && inverse_radius <= 16.
                    && corners
                        .into_iter()
                        .all(|point| (point - center).hypot() * inverse_radius < 128.)
            }
            Self::Sweep { center, .. } => {
                let nearest_pixel = Point::new(center.x.floor() + 0.5, center.y.floor() + 0.5);
                // Angle is ill-conditioned near the center. Keep the f64
                // sampler when rounding the center could change a pixel's color.
                let distance = (nearest_pixel - center).hypot();
                center.is_finite()
                    && distance > 1. / 1024.
                    && corners.into_iter().all(|point| {
                        let extent = (point - center).hypot();
                        extent <= 16384. && extent * f64::from(f32::EPSILON) * 384. < distance
                    })
            }
        }
    }
}

fn uniform_scale(x: Vec2, y: Vec2) -> Option<f64> {
    let squared = x.hypot2();
    (squared.is_finite()
        && squared > 0.
        && (y.hypot2() - squared).abs() <= squared * 1e-9
        && x.dot(y).abs() <= squared * 1e-9)
        .then(|| squared.sqrt())
}

#[cfg(test)]
mod tests;
