use super::{
    native_tests::{hold_acquire, run_event_loop},
    *,
};
use crate::scene::scroll_damage_tests::{HorizontalCards, ScrollingCards, wheel};
use kurbo::{Affine, Rect};
use plico_renderer::{FrameSource, TextContext};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow},
    window::{WindowAttributes, WindowId},
};

#[test]
#[ignore = "requires an X11 display and working wgpu adapter (can run under Xvfb)"]
fn native_window_scroll_damage_matches_full_pixels() {
    struct Probe {
        done: Arc<AtomicBool>,
        resize: Option<(WgpuWindow, Arc<dyn Window>, [u32; 2])>,
        deadline: Instant,
    }

    impl ApplicationHandler for Probe {
        fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
            let window: Arc<dyn Window> = Arc::from(
                event_loop
                    .create_window(
                        WindowAttributes::default()
                            .with_surface_size(winit::dpi::PhysicalSize::new(320, 240)),
                    )
                    .unwrap(),
            );
            let actual = window.surface_size();
            let size = [actual.width, actual.height];
            let mut gpu = WgpuWindow::new(window.clone(), false).unwrap();
            gpu.damage_enabled = true;
            let mut submitted = Vec::new();
            let mut content = Scene::new();
            let height = f64::from(size[1]);
            let width = f64::from(size[0]);
            let clip = Rect::new(12., 16., width - 12., height - 14.);
            for row in 0..20 {
                let y = f64::from(row) * 18.;
                content.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgba8(16, 69 + row, 154, 210),
                    None,
                    &Rect::new(17., y, width - 22., y + 14.).to_rounded_rect(3.),
                );
            }
            for offset in [0.25, 6.25, 9.25, 9.5, 2.5] {
                let mut scene = Scene::new();
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgb8(240, 245, 250),
                    None,
                    &Rect::new(0., 0., width, height),
                );
                scene.push_clip_layer(Affine::IDENTITY, &clip);
                scene.append_cached_scene(content.clone(), Affine::translate((0., -offset)));
                scene.pop_layer();
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgb8(15, 20, 30),
                    None,
                    &Rect::new(0., 0., width, 10.),
                );
                assert!(gpu.present(&scene, Color::WHITE).unwrap());
                let (presented_size, pixels) = gpu.read_retained_rgba().unwrap().unwrap();
                assert_eq!(presented_size, size);
                submitted.push((offset, scene, pixels));
            }
            // Compare with the same device and its AA/color rounding.
            for (offset, scene, pixels) in submitted {
                let full = gpu.capture_rgba(&scene, size, Color::WHITE).unwrap();
                assert!(pixels == full, "offset {offset}");
            }
            let mut source = plico_tree::TreeSource::new(ScrollingCards);
            let mut text = TextContext::new();
            gpu.configure_text(&mut text).unwrap();
            let mut scene = Scene::new();
            let mut submitted = Vec::new();
            for delta in [0., 2., 3., 4., 6., -2., -3., 0.5, 4.] {
                if delta != 0. {
                    assert!(source.handle_event(wheel(delta)).handled);
                }
                source
                    .render_frame(&mut scene, &mut text, (size[0], size[1]), 1.)
                    .unwrap();
                assert!(gpu.present(&scene, Color::WHITE).unwrap());
                let (_, pixels) = gpu.read_retained_rgba().unwrap().unwrap();
                submitted.push((delta, scene.clone(), pixels));
            }
            for (delta, scene, pixels) in submitted {
                let full = gpu.capture_rgba(&scene, size, Color::WHITE).unwrap();
                assert!(pixels == full, "wheel delta {delta}");
            }
            eprintln!("native scroll adapter={:?}", gpu.adapter_info());
            verify_diagonal_wheel(&mut gpu, size);
            verify_pending_cancel(&mut gpu, size);
            let resized = [size[0] + 48, size[1] + 32];
            let _ = window
                .request_surface_size(winit::dpi::PhysicalSize::new(resized[0], resized[1]).into());
            self.resize = Some((gpu, window, resized));
            self.finish_resize(event_loop);
        }

        fn window_event(
            &mut self,
            event_loop: &dyn ActiveEventLoop,
            _: WindowId,
            event: WindowEvent,
        ) {
            if matches!(event, WindowEvent::SurfaceResized(_)) {
                self.finish_resize(event_loop);
            }
        }

        fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
            if self.resize.is_some() {
                assert!(
                    Instant::now() < self.deadline,
                    "native window did not resize"
                );
                event_loop.set_control_flow(ControlFlow::WaitUntil(self.deadline));
            }
        }
    }

    impl Probe {
        fn finish_resize(&mut self, event_loop: &dyn ActiveEventLoop) {
            let Some((gpu, native, size)) = &mut self.resize else {
                return;
            };
            let actual = native.surface_size();
            if [actual.width, actual.height] != *size {
                return;
            }
            verify_resize(gpu, *size);
            self.resize = None;
            self.done.store(true, Ordering::SeqCst);
            event_loop.exit();
        }
    }

    let done = Arc::new(AtomicBool::new(false));
    run_event_loop(Probe {
        done: done.clone(),
        resize: None,
        deadline: Instant::now() + Duration::from_secs(12),
    });
    assert!(done.load(Ordering::SeqCst));
}

fn verify_diagonal_wheel(gpu: &mut WgpuWindow, size: [u32; 2]) {
    let mut submitted = Vec::new();
    let mut text = TextContext::new();
    gpu.configure_text(&mut text).unwrap();
    let mut scene = Scene::new();
    let mut source = plico_tree::TreeSource::new(HorizontalCards {
        direction: plico::Direction::Ltr,
        vertical: true,
    });
    for [x, y] in [
        [0., 0.],
        [4., 3.],
        [4., 3.],
        [-4., -3.],
        [0.25, 0.5],
        [4., 3.],
    ] {
        if [x, y] != [0., 0.] {
            let plico_renderer::UiEvent::Wheel(mut event) = wheel(y) else {
                unreachable!()
            };
            event.delta_x = x;
            assert!(
                source
                    .handle_event(plico_renderer::UiEvent::Wheel(event))
                    .handled
            );
        }
        source
            .render_frame(&mut scene, &mut text, (size[0], size[1]), 1.)
            .unwrap();
        assert!(gpu.present(&scene, Color::WHITE).unwrap());
        submitted.push((scene.clone(), gpu.read_retained_rgba().unwrap().unwrap().1));
    }
    for (scene, pixels) in submitted {
        let reference = gpu.capture_rgba(&scene, size, Color::WHITE).unwrap();
        assert!(
            pixels == reference,
            "diagonal wheel rendering differs from full replay"
        );
    }
}

fn retained_fixture(size: [u32; 2]) -> (Scene, Rect) {
    let clip = Rect::new(12., 12., f64::from(size[0]) - 12., f64::from(size[1]) - 12.);
    let mut scene = Scene::new();
    for column in 0..18 {
        for row in 0..14 {
            let x = f64::from(column) * 32.;
            let y = f64::from(row) * 24.;
            scene.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(16 + row, 69 + column, 154, 210),
                None,
                &Rect::new(x + 4., y + 4., x + 29., y + 21.).to_rounded_rect(4.),
            );
        }
    }
    (scene, clip)
}

fn moved_scene(body: &Scene, clip: Rect, offset: (f64, f64)) -> Scene {
    let mut scene = Scene::new();
    scene.push_clip_layer(Affine::IDENTITY, &clip);
    scene.append_cached_scene(body.clone(), Affine::translate(offset));
    scene.pop_layer();
    scene
}

fn verify_pending_cancel(gpu: &mut WgpuWindow, size: [u32; 2]) {
    let (body, clip) = retained_fixture(size);
    let before = moved_scene(&body, clip, (0., 0.));
    assert!(gpu.present(&before, Color::WHITE).unwrap());
    let previous = gpu.read_retained_rgba().unwrap().unwrap();
    let (release, wakes) = hold_acquire(gpu, false);

    let queued = moved_scene(&body, clip, (-7., -5.));
    assert!(!gpu.present(&queued, Color::WHITE).unwrap());
    assert!(gpu.surface_acquire_pending());
    assert!(gpu.pending_frame.is_some());
    assert!(gpu.read_retained_rgba().unwrap().unwrap() == previous);
    let abandoned = gpu.pending_frame_stats()[2];
    gpu.invalidate_presentation();
    assert!(gpu.pending_frame.is_none());
    assert_eq!(gpu.pending_frame_stats()[2], abandoned + 1);
    assert!(gpu.read_retained_rgba().unwrap().unwrap() == previous);

    release.send(()).unwrap();
    wakes.recv_timeout(Duration::from_secs(2)).unwrap();
    gpu.surface_acquire = None;
    let next = moved_scene(&body, clip, (-10., -8.));
    assert!(gpu.present(&next, Color::WHITE).unwrap());
    let next_pixels = gpu.read_retained_rgba().unwrap().unwrap().1;
    assert!(next_pixels == gpu.capture_rgba(&next, size, Color::WHITE).unwrap());
}

fn verify_resize(gpu: &mut WgpuWindow, size: [u32; 2]) {
    let old_size = gpu.read_retained_rgba().unwrap().unwrap().0;
    assert_ne!(old_size, size);
    let (body, clip) = retained_fixture(size);
    let first = moved_scene(&body, clip, (-4., -3.));
    assert!((0..3).any(|_| gpu.present(&first, Color::WHITE).unwrap()));
    let (first_size, first_pixels) = gpu.read_retained_rgba().unwrap().unwrap();
    assert_eq!(first_size, size);
    let next = moved_scene(&body, clip, (-8., -6.));
    assert!(gpu.present(&next, Color::WHITE).unwrap());
    let (next_size, next_pixels) = gpu.read_retained_rgba().unwrap().unwrap();
    assert_eq!(next_size, size);
    assert!(first_pixels == gpu.capture_rgba(&first, size, Color::WHITE).unwrap());
    assert!(next_pixels == gpu.capture_rgba(&next, size, Color::WHITE).unwrap());
    eprintln!("native resize {old_size:?} -> {size:?} restored a fresh scroll baseline");
}
