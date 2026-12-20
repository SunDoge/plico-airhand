// MyGO ui/transition.go, MIT, revision f8f8a8df. See licenses/MyGo-MIT.txt.
// Snap and rasterize at the resting origin, then move that same coverage by
// the sampled displacement. The displacement includes its fractional part.

fn horizontal(position: f64, displacement: f64) -> (f64, u8) {
    let quarter = ((position - displacement) * 4.).round() as i64;
    (
        quarter.div_euclid(4) as f64 + displacement,
        quarter.rem_euclid(4) as u8,
    )
}

fn vertical(position: f64, displacement: f64) -> f64 {
    (position - displacement).round() + displacement
}

/// Only snap axes that are rendered at the coverage bitmap's native scale.
#[inline]
pub(crate) fn place([x, y]: [f64; 2], offset: [f64; 2], snap: [bool; 2]) -> (f64, f64, u8) {
    let (x, phase) = if snap[0] {
        horizontal(x, offset[0])
    } else {
        (x, 0)
    };
    let y = if snap[1] { vertical(y, offset[1]) } else { y };
    (x, y, phase)
}

#[test]
fn independent_axis_snapping_keeps_unsnapped_coordinates() {
    let pos = [2.375, -3.625];
    let offset = [0.125, 0.125];
    assert_eq!(place(pos, offset, [true, false]), (2.125, -3.625, 1));
    assert_eq!(place(pos, offset, [false, true]), (2.375, -3.875, 0));
    assert_eq!(place(pos, offset, [false, false]), (2.375, -3.625, 0));
}

#[test]
fn translation_preserves_resting_phase_and_moves_between_pixels() {
    for rest in [-3.34, -0.25, 2.7, 100.3125] {
        let (base, phase) = horizontal(rest, 0.);
        for displacement in [-40.75, -0.55, 0.13, 2.4, 21.625] {
            let (moved, sampled_phase) = horizontal(rest + displacement, displacement);
            assert_eq!(sampled_phase, phase);
            assert_eq!(moved, base + displacement);
            assert_eq!(
                vertical(rest + displacement, displacement),
                vertical(rest, 0.) + displacement
            );
        }
    }
}
