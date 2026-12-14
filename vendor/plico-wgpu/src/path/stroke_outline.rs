use super::{hash_stroke, sk};
use crate::byte_lru::ByteLru;
use plico_renderer::PaintShape;
use std::{
    hash::{Hash, Hasher},
    mem::size_of_val,
    rc::Rc,
};

const BYTE_LIMIT: usize = 1024 * 1024;

struct StrokeOutline {
    shape: PaintShape,
    style: kurbo::Stroke,
    resolution: f32,
    path: Rc<sk::Path>,
}

pub(super) struct StrokeOutlineCache(ByteLru<u64, StrokeOutline>);

impl Default for StrokeOutlineCache {
    fn default() -> Self {
        Self(ByteLru::sparse(32))
    }
}

impl StrokeOutlineCache {
    pub(super) fn bytes(&self) -> usize {
        self.0.stats().1
    }

    pub(super) fn outline(
        &mut self,
        path: &sk::Path,
        shape: &PaintShape,
        style: &kurbo::Stroke,
        stroke: &sk::Stroke,
        transform: sk::Transform,
    ) -> Option<Rc<sk::Path>> {
        let dash = stroke.dash.as_ref()?;
        // A mapped component wider than a pixel rules out Tiny-Skia's
        // hairline branch regardless of its direction on the pixel grid.
        if !transform.is_finite()
            || !stroke.width.is_finite()
            || [transform.sx, transform.kx, transform.ky, transform.sy]
                .iter()
                .all(|scale| scale.abs() * stroke.width <= 1.)
        {
            return None;
        }
        let resolution = sk::PathStroker::compute_resolution_scale(&transform);
        let mut hash = rustc_hash::FxHasher::default();
        shape.recorded_path_metadata()?.content_hash.hash(&mut hash);
        resolution.to_bits().hash(&mut hash);
        hash_stroke(style, &mut hash);
        let key = hash.finish();
        if let Some(cached) = self.0.get(&key)
            && cached.resolution == resolution
            && cached.shape == *shape
            && cached.style == *style
        {
            return Some(cached.path.clone());
        }

        // These are the same two operations and resolution used by
        // Pixmap::stroke_path before its winding fill for a thick stroke.
        let outline = Rc::new(path.dash(dash, resolution)?.stroke(stroke, resolution)?);
        let bytes = size_of_val(outline.points()) + size_of_val(outline.verbs());
        if bytes <= BYTE_LIMIT / 4 {
            self.0.put(
                key,
                StrokeOutline {
                    shape: shape.clone(),
                    style: style.clone(),
                    resolution,
                    path: outline.clone(),
                },
                bytes,
                BYTE_LIMIT,
            );
        }
        Some(outline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path::{skia_path, skia_stroke};
    use kurbo::{BezPath, Cap, Join, Stroke};

    #[test]
    fn dashed_outlines_share_translation_and_match_direct_strokes() {
        let mut geometry = BezPath::new();
        geometry.move_to((9., 12.));
        geometry.curve_to((36., 47.), (54., 5.), (70., 36.));
        geometry.line_to((39., 54.));
        geometry.close_path();
        let shape = PaintShape::record(&geometry, 0.1);
        let path = skia_path(geometry.elements()).unwrap();
        let style = Stroke::new(3.5)
            .with_caps(Cap::Round)
            .with_join(Join::Miter)
            .with_dashes(0.75, [3., 2., 7., 1.]);
        let mut cache = StrokeOutlineCache::default();
        let mut paint = sk::Paint::default();
        paint.set_color_rgba8(36, 182, 240, 127);
        let stroke = skia_stroke(&style).unwrap();
        let transforms = [
            sk::Transform::identity(),
            sk::Transform::from_translate(0.125, 0.75),
            sk::Transform::from_translate(0.75, 0.25),
            sk::Transform::from_row(1.25, 0.25, 0.125, 0.9, 0.25, -1.75),
            sk::Transform::from_row(-1., 0., 0., 1., 96., 0.75),
        ];
        let original = cache
            .outline(&path, &shape, &style, &stroke, transforms[0])
            .unwrap();
        for (index, transform) in transforms.into_iter().enumerate() {
            let outline = cache
                .outline(&path, &shape, &style, &stroke, transform)
                .unwrap();
            if index < 3 || index == 4 {
                assert!(Rc::ptr_eq(&original, &outline));
            } else {
                assert!(!Rc::ptr_eq(&original, &outline));
            }
            let mut direct = sk::Pixmap::new(96, 94).unwrap();
            direct.stroke_path(&path, &paint, &stroke, transform, None);
            let mut cached = sk::Pixmap::new(96, 94).unwrap();
            cached.fill_path(&outline, &paint, sk::FillRule::Winding, transform, None);
            assert_eq!(cached.data(), direct.data(), "transform {index}");

            let mut white = sk::Paint::default();
            white.set_color_rgba8(255, 255, 255, 255);
            let mut rgb = sk::Pixmap::new(96, 94).unwrap();
            rgb.stroke_path(&path, &white, &stroke, transform, None);
            let mut mask = sk::Mask::new(96, 94).unwrap();
            mask.fill_path(&outline, sk::FillRule::Winding, true, transform);
            assert_eq!(
                mask.data(),
                crate::coverage_pixels::extract_alpha(rgb.data()),
                "coverage at transform {index}",
            );
        }
        let other_style = style.clone().with_dashes(1., [3., 2., 7., 1.]);
        let other_stroke = skia_stroke(&other_style).unwrap();
        assert!(!Rc::ptr_eq(
            &original,
            &cache
                .outline(&path, &shape, &other_style, &other_stroke, transforms[0])
                .unwrap(),
        ));

        let hairline = Stroke {
            width: 0.25,
            ..style
        };
        let stroke = skia_stroke(&hairline).unwrap();
        assert!(
            cache
                .outline(&path, &shape, &hairline, &stroke, transforms[0])
                .is_none()
        );
    }
}
