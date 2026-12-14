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
