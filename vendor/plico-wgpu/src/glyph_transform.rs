use kurbo::Affine;

/// The length of the transformed horizontal unit vector.
#[inline]
pub(crate) fn glyph_scale(a: f64, b: f64) -> f64 {
    if b == 0. { a.abs() } else { a.hypot(b) }
}

/// Move a uniform scale out into the raster size while retaining all
/// orientation and glyph-local transforms for the outline rasterizer.
#[inline]
pub(crate) fn normalized_glyph_transform(
    [a, b, c, d]: [f64; 4],
    scale: f64,
    glyph_transform: Option<Affine>,
) -> [f64; 6] {
    if a == scale && d == scale && b == 0. && c == 0. && glyph_transform.is_none() {
        return Affine::IDENTITY.as_coeffs();
    }
    (Affine::new([a / scale, b / scale, c / scale, d / scale, 0., 0.])
        * glyph_transform.unwrap_or(Affine::IDENTITY))
    .as_coeffs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_general_normalization_for_axis_aligned_and_transformed_glyphs() {
        for [a, b, c, d] in [
            [1., 0., 0., 1.],
            [1.25, 0., 0., 1.25],
            [2., -0., -0., 2.],
            [-2., 0., 0., 2.],
            [2., 0., -0.2, 3.],
            [0., 1.5, -1.5, 0.],
        ] {
            let scale = f64::hypot(a, b);
            assert_eq!(glyph_scale(a, b), scale);
            let basis = Affine::new([a / scale, b / scale, c / scale, d / scale, 0., 0.]);
            for glyph in [
                None,
                Some(Affine::translate((1.5, -3.)) * Affine::rotate(0.2)),
            ] {
                let expected = basis * glyph.unwrap_or(Affine::IDENTITY);
                assert_eq!(
                    normalized_glyph_transform([a, b, c, d], scale, glyph),
                    expected.as_coeffs(),
                );
            }
        }
    }
}
