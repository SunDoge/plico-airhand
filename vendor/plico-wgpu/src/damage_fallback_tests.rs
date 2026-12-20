use super::Renderer;
use crate::render_fixture::{render_full, render_incremental, render_on_white};
use kurbo::Rect;
use peniko::Color;
use plico_renderer::Scene;

#[plico_test::gpu]
fn full_fallback_preserves_history_for_small_and_unchanged_frames() {
    let (mut partial, mut full) = Renderer::test_pair();
    let mut scene = Scene::new();
    let make = |color| {
        let mut scene = Scene::new();
        scene.fill_shape(color, &Rect::new(0., 0., 80., 100.));
        scene
    };
    for color in [Color::BLACK, Color::from_rgb8(30, 90, 200)] {
        scene = make(color);
        let actual = render_on_white(&mut partial, &scene, [100, 100], true);
        let expected = render_on_white(&mut full, &scene, [100, 100], false);
        assert!(actual == expected);
        assert_eq!(
            partial.batch_stats().clears,
            0,
            "broad damage should use a full pass"
        );
        assert_eq!(partial.batch_stats().draw_calls, 1);
    }
    scene.fill_shape(Color::BLACK, &Rect::new(90., 20., 94., 24.));
    let actual = render_on_white(&mut partial, &scene, [100, 100], true);
    let expected = render_on_white(&mut full, &scene, [100, 100], false);
    assert!(actual == expected);
    assert!(partial.scene_damage_coverage([100, 100]) < 0.5);
    assert!(
        partial.batch_stats().clears > 0,
        "full fallback must not invalidate next frame's history"
    );
    let unchanged = render_on_white(&mut partial, &scene, [100, 100], true);
    assert!(unchanged == actual);
    assert_eq!(partial.batch_stats().draw_calls, 0);
}

#[plico_test::gpu]
fn broad_viewport_keeps_static_sidebar_pixels() {
    let (mut partial, mut full) = Renderer::test_pair();
    let info = partial.adapter_info();
    let single_scissor = cfg!(target_os = "linux")
        && info.backend == wgpu::Backend::Vulkan
        && info.device_type == wgpu::DeviceType::IntegratedGpu;
    for (i, color) in [Color::BLACK, Color::WHITE, Color::BLACK]
        .into_iter()
        .enumerate()
    {
        let mut scene = Scene::new();
        scene.fill_shape(
            Color::from_rgb8(128, 40, 200),
            &Rect::new(0., 0., 100., 100.),
        );
        scene.fill_shape(color, &Rect::new(28., 0., 100., 100.));
        let pixels = render_incremental(&mut partial, &scene, [100, 100]);
        let expected = render_full(&mut full, &scene, [100, 100]);
        assert!(pixels == expected);
        if i > 0 {
            assert_eq!(partial.batch_stats().clears > 0, single_scissor);
        }
    }
}

#[plico_test::gpu]
fn stacked_backgrounds_clear_once_and_restore_exposed_pixels(mut renderer: Renderer) {
    let size = [96, 48];
    for x in [20., 24.] {
        let mut scene = Scene::new();
        let full = Rect::new(0., 0., 96., 48.);
        for color in [Color::BLACK, Color::WHITE, Color::from_rgb8(30, 90, 200)] {
            scene.fill_shape(color, &full);
        }
        scene.fill_shape(Color::BLACK, &Rect::new(x, 10., x + 8., 18.));
        let pixels = render_incremental(&mut renderer, &scene, size);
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

#[plico_test::gpu]
fn moving_dot_on_partial_panel_uses_one_foreground_instance(mut renderer: Renderer) {
    let size = [128, 64];
    for x in [32, 88] {
        let mut scene = Scene::new();
        let panel = Rect::new(16., 16., 112., 48.);
        let dot = Rect::new(x as f64, 24., (x + 8) as f64, 32.);
        for (rect, color) in [(panel, Color::from_rgb8(40, 98, 210)), (dot, Color::WHITE)] {
            scene.fill_shape(color, &rect);
        }
        let pixels = render_incremental(&mut renderer, &scene, size);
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
