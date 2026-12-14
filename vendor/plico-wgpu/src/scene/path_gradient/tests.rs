use super::*;
use crate::{Draw, Renderer, image::CoverageTint};
use kurbo::{BezPath, Circle, Stroke};
use peniko::{Color, Fill, Gradient};
use plico_renderer::Scene;

#[test]
fn translation_alone_does_not_start_gpu_paint() {
    let mut scene = Scene::new();
    let gradient =
        Gradient::new_linear((0., 0.), (20., 20.)).with_stops([Color::BLACK, Color::WHITE]);
    for transform in [Affine::IDENTITY, Affine::translate((0.25, 1.))] {
        scene.fill(
            Fill::NonZero,
            transform,
            &gradient,
            None,
            &Circle::new((16., 16.), 10.),
        );
    }
    let [before, after] = &scene.commands[..] else {
        unreachable!("two fills");
    };
    assert!(!AnimatedGradient::tracks_recolor(after, before, false));
    assert!(AnimatedGradient::tracks_recolor(after, before, true));
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn radial_recolor_matches_cpu_under_similarity_transforms() {
    let size = [144, 104];
    let mut gpu = pollster::block_on(Renderer::new()).unwrap();
    gpu.wait_for_path_gradient_pipeline();
    let mut cpu = pollster::block_on(Renderer::new()).unwrap();
    cpu.force_cpu_path_gradients = true;
    let (center, radius) = ((34., 32.), 27.);
    let shape = kurbo::Ellipse::new(center, (29., 25.), 0.11);
    for (brush_transform, accelerated, extend) in [
        (
            Affine::translate((2.25, 3.5)) * Affine::rotate(0.17),
            true,
            Extend::Reflect,
        ),
        (
            Affine::translate((81., 4.)) * Affine::scale_non_uniform(-1.1, 1.1),
            true,
            Extend::Reflect,
        ),
        (
            Affine::translate((2.25, 3.5)) * Affine::rotate(0.17),
            true,
            Extend::Repeat,
        ),
        (Affine::scale_non_uniform(0.9, 1.1), false, Extend::Reflect),
    ] {
        let mut last_upload_bytes = None;
        let mut mask_id = None;
        for palette in 0..3 {
            let first = Color::from_rgba8(7, 20 + palette * 45, 189, 137);
            let gradient = Gradient::new_radial(center, radius)
                .with_stops([
                    (0.1, first),
                    (0.46, Color::TRANSPARENT),
                    (
                        0.84,
                        if extend == Extend::Repeat {
                            first
                        } else {
                            Color::from_rgba8(121, 191, 229, 214)
                        },
                    ),
                ])
                .with_extend(extend);
            let mut scene = Scene::new();
            scene.fill(
                Fill::NonZero,
                Affine::translate((25.25, 13.75)),
                &gradient,
                Some(brush_transform),
                &shape,
            );
            let prepared = gpu.prepare_scene(&scene, size).unwrap();
            let id = prepared.draw_iter().find_map(|draw| match draw {
                Draw::CoveragePath(path) if matches!(path.tint, CoverageTint::Gradient(_)) => {
                    Some(path.image.data.id())
                }
                _ => None,
            });
            let actual = gpu.render_scene(&scene, size, [0.; 4], false).unwrap();
            let expected = cpu.render_scene(&scene, size, [0.; 4], false).unwrap();
            let max = actual
                .iter()
                .zip(&expected)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap();
            assert!(max <= 1, "max channel difference {max}");
            if palette > 0 && accelerated {
                assert!(id.is_some());
                if let Some(mask) = mask_id {
                    assert_eq!(Some(mask), id);
                    assert_eq!(Some(gpu.image_upload_bytes()), last_upload_bytes);
                }
                mask_id = id;
                last_upload_bytes = Some(gpu.image_upload_bytes());
            } else if !accelerated {
                assert!(id.is_none());
            }
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn sweep_recolor_matches_cpu_at_rotated_and_mirrored_seams() {
    let size = [144, 104];
    let mut gpu = pollster::block_on(Renderer::new()).unwrap();
    gpu.wait_for_path_gradient_pipeline();
    let mut cpu = pollster::block_on(Renderer::new()).unwrap();
    cpu.force_cpu_path_gradients = true;
    let shape = kurbo::Ellipse::new((34., 32.), (29., 25.), 0.11);
    for brush_transform in [
        Affine::translate((2.25, 3.5)) * Affine::rotate(0.17),
        Affine::translate((80.5, 4.)) * Affine::scale_non_uniform(-1.1, 1.1),
    ] {
        for general in [false, true] {
            gpu.force_general_pipelines(general);
            gpu.trim_raster_cache();
            let mut mask = None;
            let mut uploads = None;
            for palette in 0..4 {
                let seam = Color::from_rgba8(
                    7,
                    20 + palette * 45,
                    189,
                    if palette == 2 { 0 } else { 137 },
                );
                let end = match palette {
                    2 => Color::from_rgba8(240, 203, 61, 0),
                    3 => Color::WHITE,
                    _ => seam,
                };
                let gradient = Gradient::new_sweep((34.15, 32.1), 0., std::f32::consts::TAU)
                    .with_stops([
                        seam,
                        Color::TRANSPARENT,
                        Color::from_rgba8(121, 191, 229, 214),
                        end,
                    ]);
                let mut scene = Scene::new();
                scene.fill(
                    Fill::EvenOdd,
                    Affine::translate((25.25, 13.75)),
                    &gradient,
                    Some(brush_transform),
                    &shape,
                );
                let prepared = gpu.prepare_scene(&scene, size).unwrap();
                let id = prepared.draw_iter().find_map(|draw| match draw {
                    Draw::CoveragePath(path) if matches!(path.tint, CoverageTint::Gradient(_)) => {
                        Some(path.image.data.id())
                    }
                    _ => None,
                });
                let actual = gpu.render_scene(&scene, size, [0.; 4], false).unwrap();
                let expected = cpu.render_scene(&scene, size, [0.; 4], false).unwrap();
                let max = actual
                    .iter()
                    .zip(&expected)
                    .map(|(&a, &b)| a.abs_diff(b))
                    .max()
                    .unwrap();
                assert!(max <= 1, "max channel difference {max}");
                if (1..3).contains(&palette) {
                    assert!(id.is_some());
                    if let Some(previous) = mask {
                        assert_eq!(Some(previous), id);
                        assert_eq!(uploads, Some(gpu.image_upload_bytes()));
                    }
                    mask = id;
                    uploads = Some(gpu.image_upload_bytes());
                } else {
                    assert!(id.is_none());
                }
            }
        }
    }
}

#[test]
fn sweep_center_on_a_pixel_stays_on_the_cpu() {
    let viewport = Rect::new(0., 0., 144., 104.);
    for (center, accelerated) in [((24.25, 20.5), true), ((24.5, 20.5), false)] {
        let mut scene = Scene::new();
        let gradient = Gradient::new_sweep(center, 0., std::f32::consts::TAU).with_stops([
            Color::BLACK,
            Color::WHITE,
            Color::BLACK,
        ]);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            &gradient,
            None,
            &Circle::new(center, 16.),
        );
        assert_eq!(
            AnimatedGradient::new(&scene.commands[0], viewport).is_some(),
            accelerated
        );
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn gpu_path_gradient_matches_cpu_and_reuses_coverage_after_recolor() {
    let size = [144, 104];
    let mut gpu = pollster::block_on(Renderer::new()).unwrap();
    gpu.wait_for_path_gradient_pipeline();
    let mut cpu = pollster::block_on(Renderer::new()).unwrap();
    cpu.force_cpu_path_gradients = true;
    let mut shape = BezPath::new();
    shape.move_to((15., 16.));
    shape.curve_to((47., 1.), (84., 72.), (114., 40.));
    shape.line_to((67., 89.));
    shape.close_path();
    for general in [false, true] {
        gpu.force_general_pipelines(general);
        gpu.trim_raster_cache();
        gpu.trim_image_cache();
        let mut mask_id = None;
        for (i, (palette, count, extend, continuous, x)) in [
            (0, 2, Extend::Pad, false, 0.),
            (1, 2, Extend::Reflect, false, 1.),
            (2, 3, Extend::Pad, false, 2.),
            (3, 4, Extend::Reflect, false, 3.25),
            (3, 4, Extend::Reflect, false, 4.25),
            (4, 5, Extend::Pad, false, 5.),
            (5, 3, Extend::Repeat, false, 6.),
            (6, 3, Extend::Repeat, true, 6.25),
            (7, 4, Extend::Repeat, true, 7.25),
        ]
        .into_iter()
        .enumerate()
        {
            let mut stops: [(f32, Color); 5] = std::array::from_fn(|stop| {
                let offset = 0.1 + 0.8 * stop as f32 / (count - 1) as f32;
                (
                    offset,
                    Color::from_rgba8(
                        46 + palette as u8 * 8,
                        53 + stop as u8 * 31,
                        184 - stop as u8 * 36,
                        105 + stop as u8 * 24,
                    ),
                )
            });
            if continuous {
                stops[count - 1].1 = stops[0].1;
            }
            let gradient = if continuous {
                Gradient::new_linear((52.5, 0.), (68.5, 0.))
            } else {
                Gradient::new_linear((20., 12.), (61., 23.))
            }
            .with_stops(&stops[..count])
            .with_extend(extend)
            .with_interpolation_alpha_space(if palette % 2 == 0 {
                InterpolationAlphaSpace::Unpremultiplied
            } else {
                InterpolationAlphaSpace::Premultiplied
            });
            let transform = Affine::new([0.98, 0.12, 0.05, 1.04, 3.625 + x, 2.25]);
            let brush_transform = Some(if continuous {
                // The period starts on a device pixel center even when the
                // covered path is sheared and clipped.
                transform.inverse()
            } else {
                Affine::translate((2.75, -3.25))
            });
            let mut scene = Scene::new();
            scene.push_clip_layer(Affine::IDENTITY, &Circle::new((74., 53.), 48.));
            scene.fill(Fill::EvenOdd, transform, &gradient, brush_transform, &shape);
            scene.stroke(
                &Stroke::new(3.5).with_dashes(0.5, [5., 4.]),
                transform,
                &gradient,
                brush_transform,
                &shape,
            );
            scene.pop_layer();
            let upload_bytes = gpu.image_upload_bytes();
            let prepared = gpu.prepare_scene(&scene, size).unwrap();
            let ids: Vec<_> = prepared
                .draw_iter()
                .filter_map(|draw| match draw {
                    Draw::CoveragePath(path) if matches!(path.tint, CoverageTint::Gradient(_)) => {
                        Some(path.image.data.id())
                    }
                    _ => None,
                })
                .collect();
            let uses_gpu = i > 0 && count <= 4 && (extend != Extend::Repeat || continuous);
            if !uses_gpu {
                assert!(ids.is_empty());
            } else {
                assert_eq!(ids.len(), 2);
                if let Some(previous) = &mask_id {
                    if i == 3 {
                        assert_ne!(*previous, ids, "a new pixel phase needs a new mask");
                    } else {
                        assert_eq!(*previous, ids, "whole pixels preserve the mask");
                    }
                }
                mask_id = Some(ids);
            }
            let actual = gpu.render_scene(&scene, size, [0.; 4], false).unwrap();
            if uses_gpu && i != 1 && i != 3 {
                assert_eq!(gpu.image_upload_bytes(), upload_bytes);
            }
            let expected = cpu.render_scene(&scene, size, [0.; 4], false).unwrap();
            let max = actual
                .iter()
                .zip(&expected)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap();
            assert!(max <= 1, "{count} {extend:?}: max channel difference {max}");
            if !general && uses_gpu {
                assert!(gpu.batch_stats().image_draw_calls > 0);
            }
        }
    }
}
