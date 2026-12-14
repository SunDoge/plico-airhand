use super::*;

#[test]
#[ignore = "requires a working wgpu adapter"]
fn opacity_only_reuses_layer_with_unchanged_shader_uniforms() {
    use kurbo::Affine;
    use plico_renderer::{Scene, ShaderEffectId, ShaderEffectSource, TextContext};

    let source = ShaderEffectSource::new(
        "fn plico_effect(uv: vec2f) -> vec4f {
            return vec4f(plico.resolution_time_scale.z, uv.x, 0., 1.);
        }",
    )
    .unwrap();
    let id = ShaderEffectId::new();
    let mut text = TextContext::new();
    let mut frame = |opacity, time| {
        let mut paint = plico_renderer::widget::PaintContext::new(48., 32., 1., &mut text);
        paint.draw_shader_effect(id, source.clone(), time, [].into());
        let mut scene = Scene::new();
        scene.push_opacity_layer(opacity);
        scene.append_scene(paint.finish(), Affine::translate((6., 8.)));
        scene.pop_layer();
        scene
    };

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut oracle = pollster::block_on(Renderer::new()).unwrap();
    oracle.force_layer_repaint = true;
    for (opacity, time, passes) in [
        (0.5, 0.25, 1),
        (0.7, 0.25, 0),
        (0.7, 0.75, 1),
        (0.5, 0.75, 0),
    ] {
        let scene = frame(opacity, time);
        let actual = renderer
            .render_scene(&scene, [64, 52], [0.; 4], false)
            .unwrap();
        let expected = oracle
            .render_scene(&scene, [64, 52], [0.; 4], false)
            .unwrap();
        assert!(actual == expected, "opacity {opacity}, shader time {time}");
        assert_eq!(renderer.batch_stats().layer_color_passes, passes);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn idle_layer_sweep_keeps_the_current_panel_and_releases_wide_layers() {
    use kurbo::{Affine, Rect};
    use peniko::{BlendMode, Color, Fill};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };

    let add_panel = |scene: &mut Scene, bounds: Rect, filter| {
        scene.push_layer(BlendMode::default(), 0.7, Affine::IDENTITY, &bounds, filter);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgb8(44, 105, 191),
            None,
            &bounds.to_rounded_rect(4.),
        );
        scene.pop_layer();
    };
    let mut wide = Scene::new();
    for row in 0..4 {
        let top = f64::from(row) * 88. + 8.;
        add_panel(&mut wide, Rect::new(8., top, 2224., top + 80.), None);
    }
    add_panel(&mut wide, Rect::new(8., 368., 80., 408.), None);
    add_panel(&mut wide, Rect::new(96., 368., 168., 408.), None);
    let mut small = Scene::new();
    add_panel(
        &mut small,
        Rect::new(8., 8., 80., 56.),
        Some(GaussianBlur {
            sigma: 1.,
            edge: BlurEdge::Transparent,
        }),
    );

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let wide_size = [2240, 416];
    let small_size = [96, 64];
    let background = [0.; 4];
    let wide_pixels = renderer
        .render_scene(&wide, wide_size, background, false)
        .unwrap();
    let small_pixels = renderer
        .render_scene(&small, small_size, background, false)
        .unwrap();
    let warm = renderer.layer_pool_stats();
    assert_eq!(warm.entries, 6);
    assert!(renderer.layer_atlas.is_some());

    for _ in 2..240 {
        assert_eq!(
            renderer
                .render_scene(&small, small_size, background, false)
                .unwrap(),
            small_pixels
        );
    }
    assert_eq!(renderer.layer_pool_stats().entries, 6);
    for _ in 240..360 {
        assert_eq!(
            renderer
                .render_scene(&small, small_size, background, false)
                .unwrap(),
            small_pixels
        );
    }
    let swept = renderer.layer_pool_stats();
    assert_eq!(swept.allocations, warm.allocations);
    assert_eq!(swept.entries, 1);
    assert!(renderer.layer_atlas.is_none());
    assert_eq!(renderer.batch_stats().layer_color_passes, 0);
    eprintln!(
        "layer pool retained bytes before={} after={}",
        warm.retained_bytes, swept.retained_bytes
    );

    assert_eq!(
        renderer
            .render_scene(&wide, wide_size, background, false)
            .unwrap(),
        wide_pixels
    );
    assert_eq!(renderer.batch_stats().layer_color_passes, 5);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn translated_standalone_layers_reserve_later_texture_hits() {
    use kurbo::{Affine, Rect};
    use peniko::{BlendMode, Color, Fill};
    use plico_renderer::Scene;

    let size = [2240, 128];
    let bg = [0.; 4];
    let frame = |offset, recolor| {
        let mut scene = Scene::new();
        for index in 0..2 {
            let y = 12. + f64::from(index) * 48. + offset;
            let bounds = Rect::new(8., y, 2216., y + 40.);
            scene.push_layer(BlendMode::default(), 0.75, Affine::IDENTITY, &bounds, None);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::WHITE,
                None,
                &bounds.to_rounded_rect(5.),
            );
            let red = if index == 0 && recolor { 210 } else { 40 };
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgb8(red, 126, 58 + index * 64),
                None,
                &Rect::new(2180., y + 7., 2206., y + 30.),
            );
            scene.pop_layer();
        }
        scene
    };
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut oracle = pollster::block_on(Renderer::new()).unwrap();
    oracle.force_layer_repaint = true;
    for (offset, recolor, passes, entries) in [
        (0., false, 2, 2),
        (1., false, 0, 2),
        (2., true, 1, 2),
        (3., true, 0, 2),
        (3.25, true, 2, 4),
        (4.25, true, 0, 4),
        (4.5, true, 2, 6),
        (4.75, true, 0, 6),
        (5.25, true, 0, 6),
    ] {
        let scene = frame(offset, recolor);
        if offset == 2. {
            let plan = renderer.plan_scene_frame(&scene, size, bg, false).unwrap();
            drop(renderer.encode_scene_plan(plan).unwrap());
            assert_eq!(renderer.batch_stats().layer_color_passes, passes);
        }
        let actual = renderer.render_scene(&scene, size, bg, false).unwrap();
        let expected = oracle.render_scene(&scene, size, bg, false).unwrap();
        assert!(actual == expected, "offset {offset}");
        assert_eq!(
            renderer.batch_stats().layer_color_passes,
            passes,
            "offset {offset}"
        );
        assert!(renderer.layer_atlas.is_none());
        assert_eq!(renderer.layer_pool_stats().entries, entries);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn inserted_layer_preserves_the_later_layers_submitted_texture() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut oracle = pollster::block_on(Renderer::new()).unwrap();
    oracle.force_layer_repaint = true;
    let size = [128, 64];
    let bg = [0.12, 0.09, 0.06, 1.];
    let frame = |inserted| {
        let mut scene = Scene::new();
        let blur = GaussianBlur {
            sigma: 2.,
            edge: BlurEdge::Transparent,
        };
        for (visible, x, color) in [
            (inserted, 16., peniko::Color::from_rgb8(36, 75, 200)),
            (true, 72., peniko::Color::from_rgb8(205, 72, 16)),
        ] {
            if visible {
                let bounds = Rect::new(x, 16., x + 20., 40.);
                scene.push_layer(
                    peniko::Compose::SrcOver,
                    0.7,
                    Affine::IDENTITY,
                    &bounds.inset(8.),
                    Some(blur),
                );
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    color,
                    None,
                    &bounds,
                );
                scene.pop_layer();
            }
        }
        scene
    };
    renderer
        .render_scene(&frame(false), size, bg, false)
        .unwrap();
    assert_eq!(renderer.batch_stats().layer_color_passes, 1);
    let changed = frame(true);
    let actual = renderer.render_scene(&changed, size, bg, false).unwrap();
    let expected = oracle.render_scene(&changed, size, bg, false).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(renderer.batch_stats().layer_color_passes, 1);
    assert_eq!(renderer.layer_pool_stats().entries, 2);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn isolated_layer_reuses_only_submitted_rasters() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut oracle = pollster::block_on(Renderer::new()).unwrap();
    oracle.force_layer_repaint = true;
    let size = [96, 64];
    let bg = [0.12, 0.09, 0.06, 1.];
    let frame = |opacity, sigma, x| {
        let mut scene = Scene::new();
        scene.push_layer(
            peniko::Compose::SrcOver,
            opacity,
            Affine::IDENTITY,
            &Rect::new(8., 6., 88., 58.),
            Some(GaussianBlur {
                sigma,
                edge: BlurEdge::Transparent,
            }),
        );
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::from_rgb8(205, 72, 16),
            None,
            &Rect::new(x, 20., x + 29., 43.),
        );
        scene.pop_layer();
        scene
    };

    let initial = frame(0.5, 2., 20.);
    let discarded = renderer
        .plan_scene_frame(&initial, size, bg, false)
        .unwrap();
    drop(renderer.encode_scene_plan(discarded).unwrap());
    assert_eq!(renderer.batch_stats().layer_color_passes, 1);

    for (index, (scene, reuse)) in [
        (initial, false),
        (frame(0.7, 2., 20.), true),
        (frame(0.8, 3., 20.), false),
        (frame(0.6, 3., 20.), true),
        (frame(0.6, 3., 24.), false),
        (frame(0.7, 3., 24.), true),
    ]
    .into_iter()
    .enumerate()
    {
        let actual = renderer.render_scene(&scene, size, bg, false).unwrap();
        let expected = oracle.render_scene(&scene, size, bg, false).unwrap();
        assert_eq!(actual, expected, "frame {index}");
        assert_eq!(
            renderer.batch_stats().layer_color_passes,
            u64::from(!reuse),
            "frame {index}"
        );
        assert_eq!(
            renderer.batch_stats().foreground_filter_pixels == 0,
            reuse,
            "frame {index}"
        );
    }

    renderer.trim_layer_pool();
    let scene = frame(0.7, 3., 24.);
    let actual = renderer.render_scene(&scene, size, bg, false).unwrap();
    assert_eq!(
        actual,
        oracle.render_scene(&scene, size, bg, false).unwrap()
    );
    assert_eq!(renderer.batch_stats().layer_color_passes, 1);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn prepared_layer_versions_survive_a_busy_frame() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut oracle = pollster::block_on(Renderer::new()).unwrap();
    oracle.force_layer_repaint = true;
    let size = [256, 64];
    let bg = [0.12, 0.09, 0.06, 1.];
    let frame = |opacity, moving, first_column| {
        let mut scene = Scene::new();
        for offset in 0..7 {
            let column = (first_column + offset) % 7;
            let x = 4. + f64::from(column) * 36.;
            let clip = Rect::new(x, 8., x + 30., 56.);
            scene.push_layer(
                peniko::Compose::SrcOver,
                opacity,
                Affine::IDENTITY,
                &clip,
                Some(GaussianBlur {
                    sigma: 2.,
                    edge: BlurEdge::Transparent,
                }),
            );
            let y = if column == 3 { moving } else { 17. };
            scene.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                peniko::Color::from_rgb8(205, 72, 16),
                None,
                &Rect::new(x + 6., y, x + 23., y + 24.),
            );
            scene.pop_layer();
        }
        scene
    };
    for (index, (scene, expected_passes, expected_preparations, expected_hits)) in [
        (frame(0.5, 17., 0), 7, 8, 0),
        (frame(0.7, 17., 0), 0, 1, 7),
        (frame(0.8, 19., 0), 1, 2, 6),
        (frame(0.6, 19., 0), 0, 1, 7),
        (frame(0.6, 19., 3), 0, 1, 7),
    ]
    .into_iter()
    .enumerate()
    {
        if index == 2 {
            // This frame stages the moved child, then fails before publishing.
            let mut rejected = frame(0.9, 19., 0);
            rejected.push_layer(
                peniko::Compose::SrcOver,
                f32::NAN,
                Affine::IDENTITY,
                &Rect::new(0., 0., 10., 10.),
                None,
            );
            rejected.pop_layer();
            assert!(renderer.prepare_scene(&rejected, size).is_err());
        }
        let before = renderer.scene_prepare_stats();
        let actual = renderer.render_scene(&scene, size, bg, false).unwrap();
        let after = renderer.scene_prepare_stats();
        oracle.trim_raster_cache();
        let expected = oracle.render_scene(&scene, size, bg, false).unwrap();
        assert_eq!(actual, expected, "frame {index}");
        assert_eq!(
            (after.0 - before.0, after.1 - before.1),
            (expected_preparations, expected_hits),
            "frame {index}"
        );
        assert_eq!(
            renderer.batch_stats().layer_color_passes,
            expected_passes,
            "frame {index}"
        );
    }
}
