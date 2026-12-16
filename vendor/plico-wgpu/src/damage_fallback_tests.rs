use super::Renderer;
use kurbo::{Affine, Rect};
use peniko::{Color, Fill};
use plico_renderer::Scene;

#[test]
#[ignore = "requires a working wgpu adapter"]
fn full_fallback_preserves_history_for_small_and_unchanged_frames() {
    let mut partial = pollster::block_on(Renderer::new()).unwrap();
    let mut full = pollster::block_on(Renderer::new()).unwrap();
    let mut scene = Scene::new();
    let make = |color| {
        let mut scene = Scene::new();
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            color,
            None,
            &Rect::new(0., 0., 80., 100.),
        );
        scene
    };
    for color in [Color::BLACK, Color::from_rgb8(30, 90, 200)] {
        scene = make(color);
        let actual = partial
            .render_scene(&scene, [100, 100], [1.; 4], true)
            .unwrap();
        let expected = full
            .render_scene(&scene, [100, 100], [1.; 4], false)
            .unwrap();
        assert!(actual == expected);
        assert_eq!(
            partial.batch_stats().clears,
            0,
            "broad damage should use a full pass"
        );
        assert_eq!(partial.batch_stats().draw_calls, 1);
    }
    scene.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::BLACK,
        None,
        &Rect::new(90., 20., 94., 24.),
    );
    let actual = partial
        .render_scene(&scene, [100, 100], [1.; 4], true)
        .unwrap();
    let expected = full
        .render_scene(&scene, [100, 100], [1.; 4], false)
        .unwrap();
    assert!(actual == expected);
    assert!(partial.scene_damage_coverage([100, 100]) < 0.5);
    assert!(
        partial.batch_stats().clears > 0,
        "full fallback must not invalidate next frame's history"
    );
    let unchanged = partial
        .render_scene(&scene, [100, 100], [1.; 4], true)
        .unwrap();
    assert!(unchanged == actual);
    assert_eq!(partial.batch_stats().draw_calls, 0);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn broad_viewport_keeps_static_sidebar_pixels() {
    let mut partial = pollster::block_on(Renderer::new()).unwrap();
    let mut full = pollster::block_on(Renderer::new()).unwrap();
    let info = partial.adapter_info();
    let single_scissor = cfg!(target_os = "linux")
        && info.backend == wgpu::Backend::Vulkan
        && info.device_type == wgpu::DeviceType::IntegratedGpu;
    for (i, color) in [Color::BLACK, Color::WHITE, Color::BLACK]
        .into_iter()
        .enumerate()
    {
        let mut scene = Scene::new();
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgb8(128, 40, 200),
            None,
            &Rect::new(0., 0., 100., 100.),
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            color,
            None,
            &Rect::new(28., 0., 100., 100.),
        );
        let pixels = partial
            .render_scene(&scene, [100, 100], [0.; 4], true)
            .unwrap();
        let expected = full
            .render_scene(&scene, [100, 100], [0.; 4], false)
            .unwrap();
        assert!(pixels == expected);
        if i > 0 {
            assert_eq!(partial.batch_stats().clears > 0, single_scissor);
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn stacked_backgrounds_clear_once_and_restore_exposed_pixels() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let size = [96, 48];
    for x in [20., 24.] {
        let mut scene = Scene::new();
        let full = Rect::new(0., 0., 96., 48.);
        for color in [Color::BLACK, Color::WHITE, Color::from_rgb8(30, 90, 200)] {
            scene.fill(Fill::NonZero, Affine::IDENTITY, color, None, &full);
        }
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &Rect::new(x, 10., x + 8., 18.),
        );
        let pixels = renderer.render_scene(&scene, size, [0.; 4], true).unwrap();
        assert_eq!(renderer.batch_stats().instances, 1);
        assert_eq!(renderer.batch_stats().clears, u64::from(x == 24.));
        for (index, pixel) in pixels.as_chunks::<4>().0.iter().copied().enumerate() {
            let covered = (x as usize..x as usize + 8).contains(&(index % 96))
                && (10..18).contains(&(index / 96));
            assert_eq!(
                pixel,
                if covered {
                    [0, 0, 0, 255]
                } else {
                    [30, 90, 200, 255]
                }
            );
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn moving_dot_on_partial_panel_uses_one_foreground_instance() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let size = [128, 64];
    for x in [32, 88] {
        let mut scene = Scene::new();
        let panel = Rect::new(16., 16., 112., 48.);
        let dot = Rect::new(x as f64, 24., (x + 8) as f64, 32.);
        for (rect, color) in [(panel, Color::from_rgb8(40, 98, 210)), (dot, Color::WHITE)] {
            scene.fill(Fill::NonZero, Affine::IDENTITY, color, None, &rect);
        }
        let pixels = renderer.render_scene(&scene, size, [0.; 4], true).unwrap();
        if x == 88 {
            assert!(renderer.batch_stats().clears > 0);
            assert_eq!(renderer.batch_stats().instances, 1);
        }
        for (i, pixel) in pixels.as_chunks::<4>().0.iter().copied().enumerate() {
            let (px, py) = (i % 128, i / 128);
            let expected = if (x..x + 8).contains(&px) && (24..32).contains(&py) {
                [255; 4]
            } else if (16..112).contains(&px) && (16..48).contains(&py) {
                [40, 98, 210, 255]
            } else {
                [0; 4]
            };
            assert_eq!(pixel, expected, "at ({px}, {py})");
        }
    }
}
