use super::{GradientPaint, sk};
use kurbo::{Affine, Point};

pub(super) fn shade(gradient: &GradientPaint, inverse: Affine, surface: &mut sk::Pixmap) {
    let width = surface.width() as usize;
    let height = surface.height() as usize;
    let rows = surface
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(width);
    shade_rows(
        gradient,
        inverse,
        width,
        height,
        rows.map(|row| {
            row.iter_mut().map(|pixel| {
                let alpha = pixel[3];
                (pixel, alpha)
            })
        }),
    );
}

pub(super) fn shade_mask(gradient: &GradientPaint, inverse: Affine, mask: &sk::Mask) -> Vec<u8> {
    let width = mask.width() as usize;
    let height = mask.height() as usize;
    let mut pixels = vec![0; mask.data().len() * 4];
    let rows = pixels.as_chunks_mut::<4>().0.chunks_exact_mut(width);
    shade_rows(
        gradient,
        inverse,
        width,
        height,
        rows.zip(mask.data().chunks_exact(width))
            .map(|(row, alpha)| row.iter_mut().zip(alpha.iter().copied())),
    );
    pixels
}

fn shade_rows<'a>(
    gradient: &GradientPaint,
    inverse: Affine,
    width: usize,
    height: usize,
    rows: impl Iterator<Item = impl Iterator<Item = (&'a mut [u8; 4], u8)>>,
) {
    let sample =
        |x: usize, y: usize| gradient.sample(inverse * Point::new(x as f64 + 0.5, y as f64 + 0.5));
    match sampling_axis(gradient, inverse, width, height) {
        Some(Axis::Horizontal) => {
            let mut colors = vec![None; width];
            for row in rows {
                for (x, ((pixel, alpha), color)) in row.zip(&mut colors).enumerate() {
                    if alpha != 0 {
                        paint(pixel, alpha, *color.get_or_insert_with(|| sample(x, 0)));
                    }
                }
            }
        }
        Some(Axis::Vertical) => {
            for (y, row) in rows.enumerate() {
                let mut color = None;
                for (pixel, alpha) in row {
                    if alpha != 0 {
                        paint(pixel, alpha, *color.get_or_insert_with(|| sample(0, y)));
                    }
                }
            }
        }
        None => {
            for (y, row) in rows.enumerate() {
                for (x, (pixel, alpha)) in row.enumerate() {
                    if alpha != 0 {
                        paint(pixel, alpha, sample(x, y));
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Axis {
    Horizontal,
    Vertical,
}

fn sampling_axis(
    gradient: &GradientPaint,
    inverse: Affine,
    width: usize,
    height: usize,
) -> Option<Axis> {
    let peniko::GradientKind::Linear(line) = gradient.kind else {
        return None;
    };
    let coeffs = inverse.as_coeffs();
    let axis = if height > 1 && line.start.y == line.end.y && coeffs[2] == 0. {
        Axis::Horizontal
    } else if width > 1 && line.start.x == line.end.x && coeffs[1] == 0. {
        Axis::Vertical
    } else {
        return None;
    };
    // Even the unused gradient coordinate must stay finite. The original
    // dot product would return NaN for an infinite coordinate times zero.
    let max_coord = f64::MAX / 4.;
    let max_coeff = max_coord / (width as f64 + height as f64 + 1.);
    (line.start.x.abs() <= max_coord
        && line.start.y.abs() <= max_coord
        && coeffs.iter().all(|value| value.abs() <= max_coeff))
    .then_some(axis)
}

fn paint(pixel: &mut [u8; 4], alpha: u8, color: [f32; 4]) {
    let coverage = alpha as f32 / 255.;
    for (channel, value) in pixel.iter_mut().zip(color) {
        *channel = (value * coverage * 255.).round().clamp(0., 255.) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use peniko::{Color, Gradient};

    #[test]
    fn row_and_column_shading_matches_independent_pixel_samples() {
        let surface = sk::Pixmap::from_vec(
            (0..13 * 19).flat_map(|i| [0, 0, 0, i as u8]).collect(),
            sk::IntSize::from_wh(13, 19).unwrap(),
        )
        .unwrap();
        let stops = [
            Color::from_rgba8(220, 80, 80, 160),
            Color::TRANSPARENT,
            Color::from_rgba8(80, 150, 220, 210),
        ];
        for (end, inverse, axis) in [
            (
                (7., 0.),
                Affine::new([-1.25, 0.5, 0., 1., 5.125, 0.]),
                Some(Axis::Horizontal),
            ),
            (
                (0., -12.),
                Affine::new([1., 0., 0.75, -1.25, 0., 2.75]),
                Some(Axis::Vertical),
            ),
            ((7., 0.), Affine::rotate(0.2), None),
            ((7., 0.), Affine::scale_non_uniform(1., f64::MAX), None),
            ((7., 16.), Affine::IDENTITY, None),
        ] {
            for extend in [
                peniko::Extend::Pad,
                peniko::Extend::Repeat,
                peniko::Extend::Reflect,
            ] {
                let gradient = GradientPaint::new(
                    &Gradient::new_linear((0., 0.), end)
                        .with_stops(stops)
                        .with_extend(extend),
                )
                .unwrap();
                assert_eq!(sampling_axis(&gradient, inverse, 13, 19), axis);
                let mut expected = surface.clone();
                for (i, pixel) in expected
                    .data_mut()
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    if pixel[3] != 0 {
                        let point =
                            inverse * Point::new((i % 13) as f64 + 0.5, (i / 13) as f64 + 0.5);
                        paint(pixel, pixel[3], gradient.sample(point));
                    }
                }
                let mut actual = surface.clone();
                shade(&gradient, inverse, &mut actual);
                assert_eq!(actual.data(), expected.data());
                let mask = sk::Mask::from_vec(
                    crate::coverage_pixels::extract_alpha(surface.data()),
                    sk::IntSize::from_wh(13, 19).unwrap(),
                )
                .unwrap();
                assert_eq!(shade_mask(&gradient, inverse, &mask), expected.data());
            }
        }
    }
}
