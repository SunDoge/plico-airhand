//! Reduction of a clip stack to a single GPU contour.
//! Based on MyGO internal/gpu/transform.go at e577a4d7 (MIT).
//! See ../../third_party/mygo-LICENSE.

use super::{geometry, uniform};
use kurbo::{Affine, Rect, Shape};
use plico_renderer::{PaintCommand, PaintShape};

const CONTINUOUS_EXTENT: f64 = 1.528665;

#[derive(Clone, Copy)]
pub(super) struct AnalyticClip {
    pub(super) rect: Rect,
    pub(super) bounds: Rect,
    pub(super) radii: [f32; 4],
    split: bool,
}

fn contains(outer: Rect, inner: Rect) -> bool {
    outer.x0 <= inner.x0 && outer.y0 <= inner.y0 && outer.x1 >= inner.x1 && outer.y1 >= inner.y1
}

impl AnalyticClip {
    pub(super) fn contour_rect(self) -> Option<[f32; 4]> {
        self.split.then(|| {
            [
                self.rect.x0,
                self.rect.y0,
                self.rect.width(),
                self.rect.height(),
            ]
            .map(|v| v as f32)
        })
    }

    pub(super) fn apply(self, quad: &mut crate::Quad) {
        // Match MyGO's opaque-clip shortcut. Keep the crop rectangle but
        // skip the per-fragment contour if every pixel of the quad is opaque.
        if matches!(quad.geometry, crate::QuadGeometry::AxisAligned) {
            let [x, y, w, h] = quad.rect.map(f64::from);
            let ink = Rect::new(x, y, x + w, y + h).inflate(1., 1.);
            if ink.is_finite() && self.opaque_over(ink) {
                return;
            }
        }
        quad.clip_radii = self.radii;
        quad.clip_contour = self.contour_rect();
    }

    fn corners(self) -> [Rect; 4] {
        std::array::from_fn(|i| {
            let r = f64::from(self.radii[i]);
            if r == 0. {
                return Rect::ZERO;
            }
            let reach = if r < 0. { -r * CONTINUOUS_EXTENT } else { r } + 1.;
            let x = if i == 1 || i == 2 {
                self.rect.x1 - reach
            } else {
                self.rect.x0
            };
            let y = if i >= 2 {
                self.rect.y1 - reach
            } else {
                self.rect.y0
            };
            Rect::new(x, y, x + reach, y + reach)
        })
    }

    pub(super) fn opaque_over(self, bounds: Rect) -> bool {
        let pixels = bounds.expand();
        contains(self.rect, pixels)
            && self
                .corners()
                .iter()
                .all(|corner| corner.intersect(pixels).is_zero_area())
    }

    // Unclamped continuous corners are scaled copies of one convex curve.
    // A diagonal inset of half a radius is inside that curve, so moving in
    // by half the radius difference contains the smaller corner as well.
    // Reserve extra room for both coverage fringes. The rectangular crop
    // remains independent and must survive replacing the outer contour.
    pub(super) fn nested_contour(
        self,
        shape: &PaintShape,
        transform: Affine,
        index: usize,
        fringe: f64,
    ) -> Option<Self> {
        if self.radii[0] >= 0. {
            return None;
        }
        let inner = contour(shape, transform, index)?;
        if inner.radii[0] >= 0. {
            return None;
        }
        let inset = fringe + 0.5 * f64::from((inner.radii[0] - self.radii[0]).max(0.));
        if !contains(self.rect, inner.rect.inflate(inset, inset)) {
            return None;
        }
        inner.crop(self.bounds)
    }

    pub(super) fn child(self, shape: &PaintShape, transform: Affine, index: usize) -> Option<Self> {
        if let Some(hard) = hard_clip(shape, transform, index) {
            self.crop(hard)
        } else {
            self.nested_contour(shape, transform, index, 1.5)
        }
    }

    /// Keep a uniform continuous contour in its own coordinates. A
    /// rectangular crop may pass through a curve or be fractional.
    pub(super) fn crop(self, hard: Rect) -> Option<Self> {
        let uniform_continuous = self.radii[0] < 0. && self.radii == [self.radii[0]; 4];
        let pixels = if uniform_continuous {
            self.bounds.expand()
        } else {
            self.bounds
        };
        if contains(hard, pixels) {
            return Some(self);
        }
        let rect = self.bounds.intersect(hard);
        if rect.width() < 1. || rect.height() < 1. {
            return None;
        }
        if uniform_continuous {
            let coverage = if !self.split {
                // Keep the contour's AA fringe and only apply the real
                // crop edge. Using rect.intersect(hard) here would multiply
                // the contour's own fractional edge coverage twice.
                self.rect.expand()
            } else {
                self.bounds
            };
            return Some(Self {
                bounds: coverage.intersect(hard),
                split: true,
                ..self
            });
        }
        if [hard.x0, hard.y0, hard.x1, hard.y1]
            .iter()
            .any(|edge| edge.fract() != 0.)
        {
            return None;
        }
        let pixels = rect.expand();
        let mut radii = self.radii;
        let moved = [
            [rect.x0 != self.rect.x0, rect.y0 != self.rect.y0],
            [rect.x1 != self.rect.x1, rect.y0 != self.rect.y0],
            [rect.x1 != self.rect.x1, rect.y1 != self.rect.y1],
            [rect.x0 != self.rect.x0, rect.y1 != self.rect.y1],
        ];
        for (i, corner) in self.corners().into_iter().enumerate() {
            if moved[i].into_iter().any(|edge| edge) {
                if !corner.intersect(pixels).is_zero_area() {
                    return None;
                }
                radii[i] = 0.;
            } else if 2. * corner.width() > rect.width() || 2. * corner.height() > rect.height() {
                // Changing the midpoint could change which corner the shader uses.
                return None;
            }
        }
        Some(Self {
            rect,
            bounds: rect,
            radii,
            split: false,
        })
    }
}

pub(super) fn hard_clip(shape: &PaintShape, transform: Affine, index: usize) -> Option<Rect> {
    let (rect, radii) = geometry(shape)?;
    uniform(transform, index).ok()?;
    radii
        .iter()
        .all(|radius| *radius == 0.)
        .then(|| transform.transform_rect_bbox(rect))
}

pub(super) fn clip_bounds(shape: &PaintShape, transform: Affine, index: usize) -> Option<Rect> {
    uniform(transform, index).ok()?;
    let bounds = transform.transform_rect_bbox(shape.bounding_box());
    bounds.is_finite().then_some(bounds)
}

pub(super) fn contour(shape: &PaintShape, transform: Affine, index: usize) -> Option<AnalyticClip> {
    let (scale, _) = uniform(transform, index).ok()?;
    let (rect, radii) = if let Some(contour) = shape.continuous_geometry() {
        let radius = f64::from(contour.radius);
        if contour.width != 0.
            || contour.smoothing != 1.
            || CONTINUOUS_EXTENT * radius >= contour.rect.width().min(contour.rect.height()) * 0.5
        {
            return None;
        }
        (contour.rect, [-radius; 4])
    } else {
        geometry(shape)?
    };
    if radii == [0.; 4] {
        return None;
    }
    let rect = transform.transform_rect_bbox(rect);
    Some(AnalyticClip {
        rect,
        bounds: rect,
        radii: radii.map(|radius| (radius * scale) as f32),
        split: false,
    })
}

/// Prove that each descendant can either use this contour, crop whole
/// corners, or replace it within its fully opaque interior. Layers and
/// erases inside an active contour still use their existing mask semantics.
pub(super) fn reduce_clip(
    commands: &[PaintCommand],
    index: usize,
    shape: &PaintShape,
    transform: Affine,
    parent: Rect,
) -> Option<AnalyticClip> {
    let clip = contour(shape, transform, index)?.crop(parent)?;
    let mut active = Some(clip);
    let mut stack = Vec::new();
    for command in &commands[1..] {
        match command {
            PaintCommand::PushClip { transform, clip } => {
                stack.push(active);
                if let Some(parent) = active {
                    let bounds = clip_bounds(clip, *transform, index)?;
                    active = if parent.opaque_over(bounds) {
                        None
                    } else {
                        Some(parent.child(clip, *transform, index)?)
                    };
                }
            }
            PaintCommand::PushLayer { .. } => {
                if active.is_some() {
                    return None;
                }
                stack.push(None);
            }
            PaintCommand::PopLayer => match stack.pop() {
                Some(parent) => active = parent,
                None => return Some(clip),
            },
            PaintCommand::Erase { .. } if active.is_some() => return None,
            _ => {}
        }
    }
    None
}
