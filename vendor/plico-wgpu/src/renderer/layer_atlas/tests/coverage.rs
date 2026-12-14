use crate::{Draw, Renderer, image::CoverageTint};
use kurbo::{Affine, BezPath, Rect, Stroke};
use peniko::{BlendMode, Brush, Color, Fill, Gradient};
use plico_renderer::Scene;

#[test]
#[ignore = "requires a working wgpu adapter"]
fn path_atlas_tiles_reuse_coverage_after_integer_motion() {
    verify_path_tiles(false);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn gradient_atlas_tiles_keep_their_local_paint_on_integer_motion() {
    verify_path_tiles(true);
}

fn verify_path_tiles(gradient: bool) {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    if gradient {
        renderer.wait_for_path_gradient_pipeline();
        separate.wait_for_path_gradient_pipeline();
    }
    let size = [196, 96];
    let sources = [44, 92, 166].map(|red| path_cards(red, gradient));
    for (step, (y, version, expected_passes)) in [
        (0., 0, 1),
        (0., 1, 1),
        (1., 1, 0),
        (1., 2, 1),
        (2., 2, 0),
        (2.25, 2, 1),
        (-24., 2, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let mut cards = Scene::new();
        cards.append_cached_scene(sources[version].clone(), Affine::translate((24., y + 24.)));
        let actual = renderer.render_scene(&cards, size, [0.; 4], false).unwrap();
        let expected = separate.render_scene(&cards, size, [0.; 4], false).unwrap();
        assert!(actual == expected, "frame {step}");
        assert_eq!(
            renderer.batch_stats().layer_color_passes,
            expected_passes,
            "frame {step}"
        );
        if step == 1 {
            let prepared = renderer.prepare_scene(&cards, size).unwrap();
            let masks = prepared.draw_iter().filter_map(|draw| match draw {
                Draw::Layer(layer) => Some(layer.scene.draw_iter()),
                _ => None,
            });
            assert_eq!(
                masks
                    .flatten()
                    .filter(|draw| matches!(
                        draw,
                        Draw::CoveragePath(path)
                            if matches!(path.tint, CoverageTint::Gradient(_)) == gradient
                    ))
                    .count(),
                4
            );
        }
    }
}

fn path_cards(red: u8, gradient: bool) -> Scene {
    let mut scene = Scene::new();
    let mut curve = BezPath::new();
    curve.move_to((0., 19.));
    curve.curve_to((6., 1.5), (15., 25.), (22., 0.));
    let color = Color::from_rgb8(red, 100, 210);
    let brush: Brush = if gradient {
        Gradient::new_linear((0., 0.), (22., 20.))
            .with_stops([color, Color::from_rgb8(80, 230, 102)])
            .into()
    } else {
        color.into()
    };
    for index in 0..4 {
        let x = f64::from(index) * 34.;
        let clip = Rect::new(x, 0., x + 32., 32.);
        scene.push_layer(BlendMode::default(), 0.75, Affine::IDENTITY, &clip, None);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &clip.to_rounded_rect(3.),
        );
        scene.stroke(
            &Stroke::new(2.).with_dashes(0.5, [4., 3.]),
            Affine::translate((x + 5., 5.)),
            &brush,
            None,
            &curve,
        );
        scene.pop_layer();
    }
    scene
}
