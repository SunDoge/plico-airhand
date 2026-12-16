//! Native Linux window fixtures and swapchain lifecycle regressions.

use super::*;
use std::cell::Cell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop},
    platform::x11::EventLoopBuilderExtX11,
    window::WindowId,
};

const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

fn x11_loop() -> EventLoop {
    let mut builder = EventLoop::builder();
    builder.with_x11().with_any_thread(true);
    builder.build().unwrap()
}
pub(super) fn run_event_loop(app: impl ApplicationHandler + 'static) {
    x11_loop().run_app(app).unwrap();
}

pub(super) fn run_on_x11(test: impl FnOnce(&dyn ActiveEventLoop) + 'static) {
    run_once(x11_loop(), test)
}

pub(super) fn run_once(event_loop: EventLoop, test: impl FnOnce(&dyn ActiveEventLoop) + 'static) {
    struct Probe<F>(Option<F>, Rc<Cell<bool>>);

    impl<F: FnOnce(&dyn ActiveEventLoop)> ApplicationHandler for Probe<F> {
        fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
            self.0.take().unwrap()(event_loop);
            self.1.set(true);
            event_loop.exit();
        }

        fn window_event(&mut self, _: &dyn ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    let ran = Rc::new(Cell::new(false));
    event_loop.run_app(Probe(Some(test), ran.clone())).unwrap();
    assert!(ran.get());
}

fn install_acquire(
    gpu: &mut WgpuWindow,
    watch_device_loss: bool,
    fetch: impl FnMut() -> wgpu::CurrentSurfaceTexture + Send + 'static,
) -> Receiver<()> {
    let (ready, wakes) = mpsc::channel();
    let wake: plico_renderer::WakeCallback = Arc::new(move || {
        let _ = ready.send(());
    });
    if watch_device_loss {
        gpu.set_surface_wake(wake.clone());
    }
    // Force the controlled test worker even in synchronous comparison mode.
    gpu.surface_wake = Some(wake.clone());
    gpu.surface_acquire = Some(crate::surface_acquire::Acquire::new(fetch, wake).unwrap());
    wakes
}

pub(super) fn hold_acquire(
    gpu: &mut WgpuWindow,
    watch_device_loss: bool,
) -> (Sender<()>, Receiver<()>) {
    let (release, gate) = mpsc::channel();
    let (began, begins) = mpsc::channel();
    let surface = gpu.surface.clone();
    let mut first = true;
    let wakes = install_acquire(gpu, watch_device_loss, move || {
        if std::mem::take(&mut first) {
            began.send(()).unwrap();
            // An unexpected synchronous wait must fail instead of hanging the test.
            gate.recv_timeout(ACQUIRE_TIMEOUT * 3).unwrap();
        }
        surface.get_current_texture()
    });
    gpu.surface_acquire.as_ref().unwrap().start();
    begins.recv_timeout(ACQUIRE_TIMEOUT).unwrap();
    (release, wakes)
}

#[test]
#[ignore = "requires an X11 display and working wgpu adapter (can run under Xvfb)"]
fn native_surface_resize_waits_for_presentation_and_uses_live_extent() {
    run_on_x11(|event_loop| {
        let window: Arc<dyn Window> = Arc::from(
            event_loop
                .create_window(
                    winit::window::WindowAttributes::default()
                        .with_surface_size(winit::dpi::LogicalSize::new(320., 240.)),
                )
                .unwrap(),
        );
        let actual = window.surface_size();
        let mut gpu = WgpuWindow::new(window, false).unwrap();
        gpu.damage_enabled = true;
        // Put the real surface into the same 1x1 configuration as
        // macOS idle trim, without relying on a mocked configure call.
        let mut small = gpu.config.clone();
        small.width = 1;
        small.height = 1;
        gpu.renderer.configure_surface(&gpu.surface, &small);
        gpu.configured_size = [1, 1];
        gpu.idle_resources.trimmed();
        for (width, height) in [(640, 480), (960, 720), (0, 0)] {
            gpu.resize(width, height);
            let configured = gpu.surface.get_configuration().unwrap();
            assert_eq!((configured.width, configured.height), (1, 1));
        }
        assert_eq!((gpu.config.width, gpu.config.height), (960, 720));
        let scene = Scene::new();
        let capture = gpu
            .capture_rgba(&scene, [actual.width, actual.height], Color::BLACK)
            .unwrap();
        assert_eq!(
            capture.len(),
            actual.width as usize * actual.height as usize * 4
        );
        let configured = gpu.surface.get_configuration().unwrap();
        assert_eq!(
            (configured.width, configured.height),
            (1, 1),
            "offscreen capture must not restore window drawables"
        );
        assert!(
            gpu.idle_resources.trimmed,
            "capture may allocate a target, but did not restore window drawables"
        );
        assert!(gpu.renderer.target_storage_bytes().0 > 0);
        let deadline = gpu
            .maintenance_deadline()
            .expect("capture arms one-shot cleanup");
        gpu.maintain(deadline);
        assert!(gpu.maintenance_deadline().is_none());
        assert_eq!(gpu.renderer.target_storage_bytes(), (0, 0));
        assert!(gpu.present(&scene, Color::BLACK).unwrap());
        if gpu.config.usage.contains(wgpu::TextureUsages::COPY_DST) && !cfg!(feature = "recording")
        {
            assert!(gpu.direct_frame.is_some());
            assert_eq!(
                gpu.renderer.target_storage_bytes(),
                (0, 0),
                "a full redraw on a newly configured surface needs no offscreen target"
            );
        }
        let configured = gpu.surface.get_configuration().unwrap();
        assert_eq!(
            (configured.width, configured.height),
            (actual.width, actual.height),
            "presentation must override stale desired sizes with the live native extent"
        );
        gpu.resize(actual.width * 2, actual.height * 2);
        gpu.resize(actual.width, actual.height);
        assert!(gpu.present(&scene, Color::BLACK).unwrap());
        assert!(
            gpu.last_present_skipped(),
            "coalesced sizes do not invalidate unchanged content"
        );
        // Exercise Wayland's idle policy on the real X11 test target.
        let mut marked = Scene::new();
        marked.fill(
            peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            Color::WHITE,
            None,
            &kurbo::Rect::new(10., 10., 30., 30.),
        );
        assert!(gpu.present(&marked, Color::BLACK).unwrap());
        if gpu.config.usage.contains(wgpu::TextureUsages::COPY_DST) {
            assert!(gpu.present(&scene, Color::WHITE).unwrap());
            assert_eq!(gpu.direct_frame.is_some(), !cfg!(feature = "recording"));
            assert!(gpu.present(&scene, Color::WHITE).unwrap());
            assert!(gpu.last_present_skipped());
            assert!(gpu.present(&marked, Color::WHITE).unwrap());
            assert!(gpu.direct_frame.is_none());
            assert!(gpu.last_damage_coverage() < 0.1);
            let (_, pixels) = gpu.read_retained_rgba().unwrap().unwrap();
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .all(|p| p == [255; 4])
            );
            assert!(gpu.present(&marked, Color::BLACK).unwrap());
            let (_, pixels) = gpu.read_retained_rgba().unwrap().unwrap();
            assert_eq!(&pixels[..4], &[0, 0, 0, 255]);
            let inside = (actual.width as usize * 15 + 15) * 4;
            assert_eq!(&pixels[inside..inside + 4], &[255; 4]);
        }
        gpu.wayland_clock = true;
        gpu.maintain(gpu.maintenance_deadline().unwrap());
        gpu.wayland_clock = false;
        assert_eq!(gpu.renderer.target_storage_bytes(), (0, 0));
        assert!(gpu.present(&marked, Color::BLACK).unwrap());
        assert!(gpu.last_present_skipped());
        assert!(gpu.read_retained_rgba().unwrap().is_none());
        assert!(gpu.present(&scene, Color::BLACK).unwrap());
        assert!(!gpu.last_present_skipped());
        assert_eq!(gpu.last_damage_coverage(), 1.);
        assert!(
            gpu.read_retained_rgba()
                .unwrap()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .all(|pixel| pixel == [0, 0, 0, 255])
        );
        // A controlled in-flight real surface acquisition must not
        // block a changed frame or mark its encoder as presented.
        let pending_stats = gpu.pending_frame_stats();
        let (release, wakes) = hold_acquire(&mut gpu, true);
        let (returned, received) = std::sync::mpsc::channel();
        let rescue = std::thread::spawn(move || {
            let nonblocking = received.recv_timeout(ACQUIRE_TIMEOUT).is_ok();
            release.send(()).unwrap();
            nonblocking
        });

        let normal_trim_at = gpu.maintenance_deadline().unwrap();
        let occluded_at =
            normal_trim_at - IdleResources::VISIBLE_DELAY + std::time::Duration::from_millis(100);
        gpu.schedule_occlusion_trim(true, occluded_at);
        let trim_at = occluded_at + IdleResources::OCCLUDED_DELAY;
        assert_eq!(gpu.maintenance_deadline(), Some(trim_at));
        gpu.maintain(trim_at);
        assert_eq!(
            gpu.maintenance_deadline(),
            Some(trim_at + std::time::Duration::from_millis(500)),
            "idle trim must reschedule while a drawable is being fetched"
        );
        assert!(gpu.renderer.target_storage_bytes().0 > 0);
        gpu.schedule_occlusion_trim(false, trim_at);
        assert_eq!(gpu.maintenance_deadline(), Some(normal_trim_at));

        let mut changed = Scene::new();
        changed.fill(
            peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            Color::from_rgb8(255, 0, 0),
            None,
            &kurbo::Rect::new(10., 10., 30., 30.),
        );
        assert!(gpu.present(&scene, Color::BLACK).unwrap());
        assert!(
            gpu.last_present_skipped(),
            "static content needs no drawable"
        );
        assert!(!gpu.surface_acquire_pending());
        assert_eq!(gpu.last_damage_coverage(), 0.);
        let pending = gpu.present(&changed, Color::BLACK).unwrap();
        assert!(
            gpu.pending_frame.is_some(),
            "encode while the fetch is blocked"
        );
        assert_eq!(gpu.pending_frame_stats()[0], pending_stats[0] + 1);
        assert!(!gpu.present(&changed, Color::BLACK).unwrap());
        assert_eq!(
            gpu.pending_frame_stats()[0],
            pending_stats[0] + 1,
            "identical retries must retain the one encoder"
        );
        let _ = returned.send(());
        assert!(
            rescue.join().unwrap(),
            "UI waited for the acquisition worker"
        );
        assert!(!pending);
        assert!(gpu.surface_acquire_pending());
        assert!(
            gpu.maintenance_deadline().is_none(),
            "waiting for a frame is active work, not idle"
        );
        wakes.recv_timeout(ACQUIRE_TIMEOUT).unwrap();
        assert!(gpu.take_surface_ready());
        assert!(!gpu.take_surface_ready());
        assert!(gpu.present(&changed, Color::BLACK).unwrap());
        assert!(
            !gpu.last_present_skipped(),
            "waiting never establishes retained pixels"
        );
        assert!(gpu.pending_frame.is_none());
        assert_eq!(
            gpu.pending_frame_stats()[1],
            pending_stats[1] + 1,
            "resume submits the encoder built before readiness"
        );
        let coverage = gpu.last_damage_coverage();
        assert!(
            coverage > 0. && coverage < 0.1,
            "small updates must stay partial after waiting, got {coverage}"
        );
        let (captured_size, pixels) = gpu.read_retained_rgba().unwrap().unwrap();
        assert_eq!(captured_size, [actual.width, actual.height]);
        let mut reference = pollster::block_on(Renderer::new()).unwrap();
        let expected = reference
            .render_scene(
                &changed,
                [actual.width, actual.height],
                Color::BLACK.components,
                false,
            )
            .unwrap();
        assert_eq!(
            pixels, expected,
            "partial resumed frame must match full replay"
        );
        // Exercise invalidation with a real blocked fetch and GPU
        // command encoder, not just a mock pending-state flag.
        let mut newer = Scene::new();
        newer.fill(
            peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            Color::from_rgb8(0, 255, 0),
            None,
            &kurbo::Rect::new(50., 10., 80., 40.),
        );
        for operation in [
            "replace",
            "capture",
            "invalidate",
            "hide",
            "trim",
            "full",
            "fit",
        ] {
            if operation == "full" {
                gpu.set_damage_tracking(false);
            }
            gpu.surface_acquire = None;
            // Isolate each lifecycle case with a fresh, drained swapchain.
            // Retained scene pixels live in the separate renderer target.
            gpu.renderer.configure_surface(&gpu.surface, &gpu.config);
            gpu.invalidate_presentation();
            let (release, wakes) = hold_acquire(&mut gpu, false);
            let old = gpu.read_retained_rgba().unwrap().unwrap().1;
            let stats = gpu.pending_frame_stats();
            // Alternate background so this cannot hit an unchanged skip.
            assert!(!gpu.present(&changed, Color::WHITE).unwrap());
            assert!(gpu.pending_frame.is_some());
            assert!(!gpu.present(&changed, Color::WHITE).unwrap());
            assert_eq!(
                gpu.pending_frame_stats()[0],
                stats[0] + 1,
                "same pending contents reuse the encoder even with damage disabled"
            );
            assert_eq!(
                gpu.read_retained_rgba().unwrap().unwrap().1,
                old,
                "encoding alone cannot alter the last presented pixels"
            );
            match operation {
                "replace" => {
                    assert!(!gpu.present(&newer, Color::BLACK).unwrap());
                    assert_eq!(gpu.pending_frame_stats()[0], stats[0] + 2);
                    assert!(gpu.pending_frame.is_some());
                }
                "capture" => {
                    gpu.capture_rgba(&newer, [80, 80], Color::BLACK).unwrap();
                }
                "invalidate" => gpu.invalidate_presentation(),
                "full" => gpu.set_damage_tracking(true),
                _ => {}
            }
            release.send(()).unwrap();
            wakes.recv_timeout(ACQUIRE_TIMEOUT).unwrap();
            match operation {
                "hide" => gpu.prepare_hide(),
                "trim" => gpu.trim_gpu_cache(),
                "fit" => gpu.configured_size = [1, 1],
                _ => {}
            }
            if operation != "fit" {
                assert_eq!(
                    gpu.pending_frame_stats()[2],
                    stats[2] + 1,
                    "{operation} abandons the old encoder exactly once"
                );
            }
            if operation != "replace" && operation != "fit" {
                assert!(gpu.pending_frame.is_none());
            }
            let mut presented = false;
            for _ in 0..3 {
                if gpu.present(&newer, Color::BLACK).unwrap() {
                    presented = true;
                    break;
                }
                // Synchronous surface failures need a bounded retry;
                // only a worker waiter promises a readiness wake.
                if gpu.surface_acquire_pending() {
                    if operation == "trim" {
                        assert!(
                            gpu.read_retained_rgba().unwrap().is_none(),
                            "unsubmitted target is not retained pixels"
                        );
                    }
                    wakes
                        .recv_timeout(ACQUIRE_TIMEOUT)
                        .unwrap_or_else(|error| panic!("{operation}: fetch wake: {error:?}"));
                }
            }
            assert!(presented, "{operation}: bounded acquisition recovery");
            assert_eq!(
                gpu.pending_frame_stats()[2],
                stats[2] + 1,
                "{operation}: no old encoder survives recovery"
            );
            assert!(!gpu.last_present_skipped());
            let pixels = gpu.read_retained_rgba().unwrap().unwrap().1;
            let expected = reference
                .render_scene(
                    &newer,
                    [actual.width, actual.height],
                    Color::BLACK.components,
                    false,
                )
                .unwrap();
            assert_eq!(
                pixels, expected,
                "{operation}: no stale uploads, false skips or old target"
            );
        }
        let retained = gpu.renderer.target_storage_bytes();
        gpu.prepare_hide();
        assert_eq!(
            gpu.renderer.target_storage_bytes(),
            retained,
            "pre-hide acquisition drain preserves the native animation image"
        );
        gpu.renderer.configure_surface(&gpu.surface, &small);
        gpu.configured_size = [1, 1];
        gpu.maintain(gpu.maintenance_deadline().unwrap());
        assert_eq!(gpu.maintenance_deadline(), None);
        assert_eq!(gpu.renderer.target_storage_bytes(), (0, 0));
        // configure() would panic if the prefetched SurfaceTexture
        // were still live; this exercises drain with real GPU owners.
        gpu.renderer.configure_surface(&gpu.surface, &small);
        gpu.configured_size = [1, 1];
        assert!(gpu.present(&scene, Color::BLACK).unwrap());
        gpu.surface_acquire = None;
        let failure_wakes =
            install_acquire(&mut gpu, false, || panic!("controlled acquisition failure"));
        assert!(!gpu.present(&scene, Color::WHITE).unwrap());
        failure_wakes.recv_timeout(ACQUIRE_TIMEOUT).unwrap();
        assert!(gpu.present(&scene, Color::WHITE).is_err());
        assert!(!gpu.surface_prefetch_enabled());
        assert!(
            gpu.pending_frame.is_none(),
            "failed fetch cannot retain its encoder"
        );
        assert!(
            gpu.present(&scene, Color::WHITE).unwrap(),
            "a failed worker must leave synchronous recovery available"
        );
    });
}
