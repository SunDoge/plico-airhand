//! Pixel readback helpers shared by unit and integration tests.
use super::{Draw, Renderer};
use plico_renderer::Scene;

#[track_caller]
pub fn render_draws(
    renderer: &mut Renderer,
    draws: &[Draw<'_>],
    size: [u32; 2],
    background: [f32; 4],
) -> Vec<u8> {
    renderer.render_items(draws, size, background, 0.).unwrap()
}

#[track_caller]
pub fn render_against(
    renderer: &mut Renderer,
    scene: &Scene,
    size: [u32; 2],
    background: [f32; 4],
) -> Vec<u8> {
    renderer
        .render_scene(scene, size, background, false)
        .unwrap()
}

#[track_caller]
pub fn render_full(renderer: &mut Renderer, scene: &Scene, size: [u32; 2]) -> Vec<u8> {
    render_against(renderer, scene, size, [0.; 4])
}

#[track_caller]
pub fn render_incremental(renderer: &mut Renderer, scene: &Scene, size: [u32; 2]) -> Vec<u8> {
    renderer.render_scene(scene, size, [0.; 4], true).unwrap()
}

#[track_caller]
pub fn render_on_white(
    renderer: &mut Renderer,
    scene: &Scene,
    size: [u32; 2],
    incremental: bool,
) -> Vec<u8> {
    renderer
        .render_scene(scene, size, [1.; 4], incremental)
        .unwrap()
}

#[track_caller]
pub fn renderer_pair() -> (Renderer, Renderer) {
    (
        pollster::block_on(Renderer::new()).unwrap(),
        pollster::block_on(Renderer::new()).unwrap(),
    )
}

/// Exercise the native text service when the renderer was built with one.
/// An available backend that fails to initialize must still fail the test.
#[track_caller]
pub fn configure_native_text(
    renderer: &mut Renderer,
    text: &mut plico_renderer::TextContext,
    scale: f64,
) -> bool {
    #[cfg(all(
        feature = "system-text",
        any(target_os = "linux", target_os = "windows", target_os = "macos")
    ))]
    {
        renderer.configure_text(text, scale).unwrap();
        true
    }
    #[cfg(not(all(
        feature = "system-text",
        any(target_os = "linux", target_os = "windows", target_os = "macos")
    )))]
    {
        let _ = (renderer, text, scale);
        false
    }
}
