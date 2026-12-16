use super::*;
use crate::WgpuWindow;
use crate::window::native_tests::run_on_x11;
use peniko::Color;
use plico_renderer::Scene;
use std::time::{Duration, Instant};
use winit::{
    event_loop::ActiveEventLoop,
    window::{Window, WindowAttributes},
};

fn create_window(event_loop: &dyn ActiveEventLoop) -> Arc<dyn Window> {
    Arc::from(
        event_loop
            .create_window(
                WindowAttributes::default()
                    .with_visible(false)
                    .with_surface_size(winit::dpi::PhysicalSize::new(96, 64)),
            )
            .unwrap(),
    )
}

#[test]
#[ignore = "requires X11 and a wgpu adapter; run separately from other event-loop tests"]
fn windows_share_one_device_and_keep_independent_frames() {
    run_on_x11(|event_loop| {
        let mut first = WgpuWindow::new(create_window(event_loop), false).unwrap();
        let mut second = WgpuWindow::new(create_window(event_loop), false).unwrap();
        assert!(Rc::ptr_eq(&first.device, &second.device));
        assert!(!Arc::ptr_eq(&first.surface, &second.surface));
        assert_eq!(first.renderer.pipeline_compilations(), 1);
        assert_eq!(second.renderer.pipeline_compilations(), 0);

        let mut quad = crate::Quad::new([0.0, 0.0, 8.0, 8.0], [1.0, 0.0, 0.0, 1.0]);
        quad.material = true;
        let default_pixels = second
            .renderer
            .render(&[quad], [8, 8], [0.0; 4], 0.0)
            .unwrap();
        let material =
            "fn plico_material(m: Material) -> vec4f { return vec4f(0.0, 0.0, 1.0, 1.0); }";
        assert!(pollster::block_on(first.renderer.set_material(material)).unwrap());
        let custom_pixels = first
            .renderer
            .render(&[quad], [8, 8], [0.0; 4], 0.0)
            .unwrap();
        assert_ne!(custom_pixels, default_pixels);
        assert_eq!(
            second
                .renderer
                .render(&[quad], [8, 8], [0.0; 4], 0.0)
                .unwrap(),
            default_pixels
        );
        assert!(pollster::block_on(first.renderer.set_material(crate::DEFAULT_MATERIAL)).unwrap());
        assert_eq!(first.renderer.pipeline_compilations(), 2);
        assert_eq!(
            first
                .renderer
                .render(&[quad], [8, 8], [0.0; 4], 0.0)
                .unwrap(),
            default_pixels
        );

        let mut plus_scene = Scene::new();
        let area = kurbo::Rect::new(0.0, 0.0, 8.0, 8.0);
        plus_scene.push_layer(
            peniko::Compose::Plus,
            0.5,
            kurbo::Affine::IDENTITY,
            &area,
            None,
        );
        plus_scene.fill(
            peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            Color::WHITE,
            None,
            &area,
        );
        plus_scene.pop_layer();
        let blended = first
            .renderer
            .render_scene(&plus_scene, [8, 8], [0.0; 4], false)
            .unwrap();
        assert_eq!(
            second
                .renderer
                .render_scene(&plus_scene, [8, 8], [0.0; 4], false)
                .unwrap(),
            blended
        );
        let erase = [crate::Draw::Erase(&quad)];
        let erased = first
            .renderer
            .render_items(&erase, [8, 8], [1.0; 4], 0.0)
            .unwrap();
        assert_eq!(
            second
                .renderer
                .render_items(&erase, [8, 8], [1.0; 4], 0.0)
                .unwrap(),
            erased
        );
        assert_eq!(first.renderer.pipeline_compilations(), 4);
        assert_eq!(second.renderer.pipeline_compilations(), 0);

        let scene = Scene::new();
        let red = Color::from_rgba8(255, 0, 0, 255);
        let blue = Color::from_rgba8(0, 0, 255, 255);
        assert!(first.present_initial(&scene, red).unwrap());
        assert!(second.present_initial(&scene, blue).unwrap());
        let (_, first_pixels) = first.read_retained_rgba().unwrap().unwrap();
        let (_, second_pixels) = second.read_retained_rgba().unwrap().unwrap();
        assert_eq!(&first_pixels[..4], &[255, 0, 0, 255]);
        assert_eq!(&second_pixels[..4], &[0, 0, 255, 255]);

        let pixel = [20, 100, 180, 255];
        let image = crate::image::ImageQuad::new(
            crate::Quad::new([0., 0., 8., 8.], [1.; 4]),
            peniko::ImageData {
                data: peniko::Blob::new(Arc::new(pixel.to_vec())),
                format: peniko::ImageFormat::Rgba8,
                alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
                width: 1,
                height: 1,
            },
        );
        let render_image = |renderer: &mut Renderer| {
            assert_eq!(
                renderer
                    .render_items(&[crate::Draw::Image(&image)], [8, 8], [0.; 4], 0.)
                    .unwrap(),
                pixel.repeat(64)
            );
        };
        render_image(&mut first.renderer);
        render_image(&mut second.renderer);

        let previous = Rc::downgrade(&first.device);
        let first_surface = Arc::downgrade(&first.surface);
        let second_surface = Arc::downgrade(&second.surface);
        let first_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let second_wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for (window, wakes) in [(&mut first, &first_wakes), (&mut second, &second_wakes)] {
            let wakes = wakes.clone();
            window.set_surface_wake(Arc::new(move || {
                wakes.fetch_add(1, Ordering::Relaxed);
            }));
        }
        let mut text = plico_renderer::TextContext::new();
        #[cfg(feature = "system-text")]
        first.configure_text(&mut text).unwrap();
        let prior_text = text.cache_generation();
        second.device.device.destroy();
        let mut third = WgpuWindow::new(create_window(event_loop), false).unwrap();
        assert!(first.device_lost());
        assert!(second.device_lost());
        assert!(first_wakes.load(Ordering::Relaxed) >= 1);
        assert!(second_wakes.load(Ordering::Relaxed) >= 1);
        assert!(first.take_surface_ready());
        assert!(second.take_surface_ready());
        assert!(second.present(&scene, blue).is_err());
        assert!(!Rc::ptr_eq(&second.device, &third.device));
        assert!(third.present_initial(&scene, red).unwrap());

        for (window, surface, color, expected) in [
            (&mut first, first_surface, blue, [0, 0, 255, 255]),
            (&mut second, second_surface, red, [255, 0, 0, 255]),
        ] {
            assert!(window.recover_device().unwrap());
            assert!(!window.recover_device().unwrap());
            assert!(Rc::ptr_eq(&window.device, &third.device));
            assert!(Arc::ptr_eq(&window.surface, &surface.upgrade().unwrap()));
            assert!(window.read_retained_rgba().unwrap().is_none());
            let deadline = Instant::now() + Duration::from_secs(3);
            while !window.present(&scene, color).unwrap() {
                assert!(window.surface_acquire_pending() && Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            let (_, pixels) = window.read_retained_rgba().unwrap().unwrap();
            assert_eq!(&pixels[..4], &expected);
            render_image(&mut window.renderer);
        }
        #[cfg(feature = "system-text")]
        {
            first.configure_text(&mut text).unwrap();
            assert_ne!(prior_text, text.cache_generation());
        }
        #[cfg(not(feature = "system-text"))]
        let _ = (prior_text, &mut text);
        assert!(previous.upgrade().is_none());
        drop(first);
        assert!(second.present(&scene, red).unwrap());
        drop(second);

        let last_device = Rc::downgrade(&third.device);
        let last_pool = Rc::downgrade(&third.gpu_pool);
        drop(third);
        assert!(last_device.upgrade().is_none());
        assert!(last_pool.upgrade().is_none());
    });
}

#[cfg(not(feature = "recording"))]
#[test]
#[ignore = "requires X11 and a wgpu adapter; run separately from other event-loop tests"]
fn private_windows_never_export_the_shared_queue() {
    run_on_x11(|event_loop| {
        let open = || WgpuWindow::new(create_window(event_loop), false).unwrap();
        let public = open();
        let private = crate::with_private_gpu_queue(|| {
            let mut a = open();
            let b = open();
            assert!(Rc::ptr_eq(&a.device, &b.device));
            assert!(!Rc::ptr_eq(&a.device, &public.device));
            assert!(b.gpu_context().is_none());
            drop(b);
            assert!(a.present_initial(&Scene::new(), Color::BLACK).unwrap());
            a
        });
        assert!(private.gpu_context().is_none());
        let next = open();
        assert!(next.gpu_context().is_some());
        assert!(Rc::ptr_eq(&next.device, &public.device));
    });
}

#[cfg(not(feature = "recording"))]
#[test]
#[ignore = "requires Wayland, opaque RGBA8 Vulkan presentation and a separate test process"]
fn wayland_private_swapchains_retire_independently() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{ShaderEffectId, ShaderEffectSource, TextContext, widget::PaintContext};
    use winit::{event_loop::EventLoop, platform::wayland::EventLoopBuilderExtWayland};
    let mut builder = EventLoop::builder();
    builder.with_wayland().with_any_thread(true);
    crate::with_private_gpu_queue(|| {
        crate::window::native_tests::run_once(builder.build().unwrap(), |event_loop| {
            let open = || {
                let mut gpu =
                    WgpuWindow::new_with_wayland_clock(create_window(event_loop), false).unwrap();
                assert!(gpu.swap.is_some());
                gpu.set_damage_tracking(true);
                assert!(gpu.present_initial(&Scene::new(), Color::BLACK).unwrap());
                assert_eq!(gpu.swap.as_ref().unwrap().cached_views().count(), 0);
                gpu
            };
            let mut a = open();
            let mut b = open();
            assert!(Rc::ptr_eq(&a.device, &b.device));
            let draw = |gpu: &mut WgpuWindow, x: f64| {
                let mut scene = Scene::new();
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    Color::WHITE,
                    None,
                    &Rect::new(x, 2., x + 12., 14.),
                );
                assert!((0..8).any(|_| gpu.present(&scene, Color::BLACK).unwrap()));
                assert!(gpu.swap.is_some());
                assert!(!gpu.last_present_skipped());
            };
            let size = b.configured_size;
            let layout = crate::readback::Layout {
                size,
                pitch: (size[0] * 4).div_ceil(256) * 256,
            };
            let buffer = layout.allocate(&b.device.device, "Wayland presented pixels");
            b.swap.as_mut().unwrap().capture = Some((layout, buffer.clone()));
            let verify = |gpu: &mut WgpuWindow| {
                let rx = layout.map(&buffer);
                gpu.device
                    .device
                    .poll(wgpu::PollType::wait_indefinitely())
                    .unwrap();
                rx.recv().unwrap().unwrap();
                let actual = layout.pixels(&buffer).unwrap();
                let (_, expected) = gpu.read_retained_rgba().unwrap().unwrap();
                assert!(
                    actual == expected,
                    "swapchain image differs from a full replay"
                );
            };
            for i in 0..10 {
                draw(&mut a, i as f64);
                draw(&mut b, (20 - i) as f64);
            }
            verify(&mut b);
            // Exercise the same swapchain handoff as a resize, without
            // relying on the compositor accepting a requested window size.
            b.configure_window_surface().unwrap();
            b.swap.as_mut().unwrap().capture = Some((layout, buffer.clone()));
            draw(&mut b, 23.);
            verify(&mut b);
            let views: Vec<_> = a.swap.as_ref().unwrap().cached_views().cloned().collect();
            assert!(!views.is_empty());
            // An effect reading its backdrop needs a conventional retained target.
            let mut text = TextContext::new();
            let mut paint = PaintContext::new(96., 64., 1., &mut text);
            let effect = ShaderEffectSource::with_backdrop(
                "fn plico_effect(uv:vec2f)->vec4f { return plico_backdrop_at(uv); }",
                true,
            )
            .unwrap();
            paint.draw_shader_effect(ShaderEffectId::new(), effect, 0., [].as_slice().into());
            let mut scene = Scene::new();
            scene.append_scene(paint.finish(), Affine::IDENTITY);
            assert_eq!(a.configured_size, size);
            a.swap.as_mut().unwrap().capture = Some((layout, buffer.clone()));
            assert!((0..8).any(|_| a.present(&scene, Color::WHITE).unwrap()));
            assert!(a.swap.as_ref().unwrap().capture.is_some());
            assert!(a.direct_frame.is_none());
            verify(&mut a);
            let (_, pixels) = a.read_retained_rgba().unwrap().unwrap();
            assert!(pixels.iter().all(|&channel| channel == 255));
            // Rotate through the copied image again after resuming direct draws.
            for i in 0..10 {
                draw(&mut a, (30 + i) as f64);
                assert!(a.direct_frame.is_some());
                verify(&mut a);
            }
            for view in views {
                assert!(a.swap.as_ref().unwrap().cached_views().any(|v| *v == view));
            }
            a.retire_preserved(None).unwrap();
            assert!(a.swap.is_none());
            assert!(a.gpu_context().is_none());
            drop(a);
            b.trim_gpu_cache();
            draw(&mut b, 30.);
            verify(&mut b);
        })
    });
}
