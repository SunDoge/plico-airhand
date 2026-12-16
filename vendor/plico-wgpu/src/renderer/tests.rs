#[test]
fn damage_selection_reuses_storage_without_retaining_draws() {
    let mut scratch = PassScratch::default();
    for x in [1., 2., 3.] {
        let quad = Quad::new([x, 0., 4., 4.], [1.; 4]);
        let draws = [crate::Draw::Quad(&quad); 128];
        let mut selected = std::mem::take(&mut scratch.selected);
        let prior = selected.capacity();
        DrawSource::Borrowed(&draws).select_damage(&[[0, 0, 10, 10]], &mut selected);
        assert_eq!(selected.len(), draws.len());
        if prior > 0 {
            assert_eq!(selected.capacity(), prior);
        }
        let allocation = selected.as_ptr();
        scratch.recycle_selection(selected);
        assert!(scratch.selected.is_empty());
        assert_eq!(scratch.selected.as_ptr(), allocation);
    }
    scratch.recycle_selection(vec![crate::Draw::ResetMask; 262_144]);
    assert!(scratch.selected.capacity() < 262_144);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn group_backdrop_seed_overwrites_covered_pixels_and_clears_exposed_edges() {
    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    let context = crate::backdrop_context::Context::new(&renderer.device, [6, 5], [10., 20.]);
    let pixel = |x, y| [x as u8 * 30, y as u8 * 40, 11, 255];
    let source: Vec<_> = (0..5)
        .flat_map(|y| (0..6).flat_map(move |x| pixel(x, y)))
        .collect();
    renderer.queue.write_texture(
        context.texture.as_image_copy(),
        &source,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(6 * 4),
            rows_per_image: Some(5),
        },
        context.texture.size(),
    );

    let size = [4, 3];
    for (x, y) in [(11, 21), (8, 22), (16, 20)] {
        // Leave opaque pixels in the pooled target before each capture.
        renderer.render(&[], size, [1.; 4], 0.).unwrap();
        let mut encoder = renderer.device.create_command_encoder(&Default::default());
        context.seed(
            &mut encoder,
            &renderer.target.as_ref().unwrap().view,
            [x as f32, y as f32],
        );
        renderer.queue.submit([encoder.finish()]);
        let (_, pixels) = renderer.read_retained_rgba().unwrap().unwrap();
        for (index, actual) in pixels.as_chunks::<4>().0.iter().enumerate() {
            let sx = x - 10 + index as i32 % 4;
            let sy = y - 20 + index as i32 / 4;
            let expected = if (0..6).contains(&sx) && (0..5).contains(&sy) {
                pixel(sx, sy)
            } else {
                [0; 4]
            };
            assert_eq!(*actual, expected, "target ({x}, {y}), source ({sx}, {sy})");
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn backdrop_group_composites_each_disjoint_scissor() {
    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    let size = [8, 3];
    renderer.render(&[], size, [1.; 4], 0.).unwrap();
    let make_view = |color: [u8; 4]| {
        let context = crate::backdrop_context::Context::new(&renderer.device, size, [0.; 2]);
        renderer.queue.write_texture(
            context.texture.as_image_copy(),
            &color.repeat(24),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(32),
                rows_per_image: Some(3),
            },
            context.texture.size(),
        );
        context.view
    };
    let mut marker: super::Instance = bytemuck::Zeroable::zeroed();
    marker.rect = [0., 0., 8., 3.];
    marker.clip = marker.rect;
    let group = super::backdrop::GroupComposite {
        output: make_view([200, 140, 80, 255]),
        backdrop: make_view([40, 60, 80, 255]),
        backdrop_origin: [0.; 2],
        marker,
        alpha: 0.25,
    };
    let mut encoder = renderer.device.create_command_encoder(&Default::default());
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: &renderer.target.as_ref().unwrap().view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Store,
            },
        })],
        ..Default::default()
    });
    let areas = [[0, 0, 2, 3], [6, 0, 2, 3]];
    assert_eq!(
        renderer.composite_backdrop_group(group, [0.; 2], size, &areas, &mut pass),
        2
    );
    drop(pass);
    renderer.queue.submit([encoder.finish()]);
    let (_, pixels) = renderer.read_retained_rgba().unwrap().unwrap();
    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        let expected = if (2..6).contains(&(index % 8)) {
            [255; 4]
        } else {
            [80, 80, 80, 255]
        };
        assert_eq!(*pixel, expected, "pixel {index}");
    }
}

#[test]
#[cfg(not(target_arch = "wasm32"))]
fn dropping_class_pipeline_worker_cancels_and_joins() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_worker = cancelled.clone();
    let (finished, observed) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !cancel_worker.load(Ordering::Relaxed) {
            assert!(
                std::time::Instant::now() < deadline,
                "worker was not cancelled"
            );
            std::thread::yield_now();
        }
        finished.send(()).unwrap();
    });
    drop(super::ClassPipelineWorker {
        cancelled,
        thread: Some(thread),
    });
    assert_eq!(observed.try_recv(), Ok(()));
}

#[test]
fn interior_clip_preserves_edges_masks_and_nonfill_instances() {
    use bytemuck::Zeroable;
    let mut base = super::Instance::zeroed();
    base.rect = [10., 10., 20., 20.];
    base.clip = [0., 0., 40., 40.];
    base.clip_params[0] = 1.;
    for (rect, expected) in [
        ([10., 10., 20., 20.], -1.),
        ([3., 3., 34., 34.], -1.),
        ([2.99, 3., 34., 34.], 1.),
        ([10., 10., 27.01, 20.], 1.),
        ([0., 0., 40., 40.], 1.),
    ] {
        let mut i = base;
        i.rect = rect;
        super::skip_interior_clip(&mut i);
        assert_eq!(i.clip_params[0], expected, "{rect:?}");
    }
    for kind in 0..5 {
        let mut i = base;
        match kind {
            0 => i.clip_params[2] = 1., // rounded/path mask
            1 => i.config[1] = 1.,      // material
            2 => i.config[2] = 1.,      // shadow
            3 => i.color2[0] = 1.,      // gradient
            _ => i.color[3] = 3.,       // deferred layer marker
        }
        super::skip_interior_clip(&mut i);
        assert_eq!(i.clip_params[0], 1.);
    }
    let mut rounded = base;
    rounded.clip_params[0] = 2.;
    rounded.mask_rect = [16.; 4];
    assert!(!super::skip_interior_clip(&mut rounded));
    assert_eq!(rounded.clip_params[0], 2.);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
#[cfg(not(target_arch = "wasm32"))]
fn unavailable_class_pipelines_fall_back_to_identical_general_pixels() {
    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    let mut gradient = crate::Quad::new([8., 8., 112., 112.], [1., 0.2, 0.1, 1.]);
    gradient.colors[1] = [0.1, 0.3, 1., 1.];
    let mut shadow = crate::Quad::new([16., 16., 96., 96.], [0., 0., 0., 0.5]);
    shadow.shadow_sigma = 6.;
    let plain = crate::Quad::new([0., 0., 128., 128.], [0.9, 0.9, 0.9, 1.]);
    let quads = [plain, gradient, shadow];

    renderer.force_general_pipelines(true);
    let general = renderer.render(&quads, [128, 128], [0.; 4], 0.).unwrap();
    let image = crate::image::ImageQuad::new(
        crate::Quad::new([0., 0., 128., 128.], [1.; 4]),
        peniko::ImageData {
            data: peniko::Blob::new(std::sync::Arc::new(vec![255, 0, 0, 255, 0, 0, 255, 255])),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
            width: 2,
            height: 1,
        },
    );
    let general_image = renderer
        .render_items(&[crate::Draw::Image(&image)], [128, 128], [0.; 4], 0.)
        .unwrap();
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    let (layout, general_glyphs) = {
        let mut request = crate::text::TextRequest::new("AA🙂");
        request.family = "Noto Sans, Noto Color Emoji, sans-serif";
        request.size = 180.;
        let layout = renderer.layout_text(&request).unwrap();
        let pixels = renderer
            .render_items(
                &[crate::Draw::Text(crate::text::TextRun::new(
                    &layout,
                    [8., 8.],
                    [0.2, 0.4, 0.8, 0.9],
                ))],
                [640, 240],
                [0.; 4],
                0.,
            )
            .unwrap();
        (layout, pixels)
    };

    // Keep all specialized pipelines logically unavailable for this frame.
    renderer.class_pipelines_pending = true;
    renderer.force_general_pipelines(false);
    let fallback = renderer.render(&quads, [128, 128], [0.; 4], 0.).unwrap();
    assert_eq!(fallback, general);
    assert_eq!(renderer.batch_stats().plain_draw_calls, 0);
    assert_eq!(renderer.batch_stats().fill_draw_calls, 0);
    assert_eq!(renderer.batch_stats().shadow_draw_calls, 0);
    assert_eq!(renderer.batch_stats().glyph_draw_calls, 0);
    assert_eq!(renderer.batch_stats().color_glyph_draw_calls, 0);
    assert_eq!(renderer.batch_stats().image_draw_calls, 0);
    let fallback_image = renderer
        .render_items(&[crate::Draw::Image(&image)], [128, 128], [0.; 4], 0.)
        .unwrap();
    assert_eq!(fallback_image, general_image);
    assert_eq!(renderer.batch_stats().image_draw_calls, 0);
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    {
        let fallback_glyphs = renderer
            .render_items(
                &[crate::Draw::Text(crate::text::TextRun::new(
                    &layout,
                    [8., 8.],
                    [0.2, 0.4, 0.8, 0.9],
                ))],
                [640, 240],
                [0.; 4],
                0.,
            )
            .unwrap();
        assert_eq!(fallback_glyphs, general_glyphs);
        assert_eq!(renderer.batch_stats().glyph_draw_calls, 0);
        assert_eq!(renderer.batch_stats().color_glyph_draw_calls, 0);
    }
}

#[cfg(all(target_os = "linux", feature = "system-text"))]
#[test]
#[ignore = "requires a working wgpu adapter"]
fn joined_plain_glyph_runs_preserve_pixels_and_order() {
    use crate::text::{TextRequest, TextRun};
    use crate::{Draw, Quad, Renderer};

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    for pipeline in renderer.pipelines.classes.iter() {
        pipeline.wait();
    }
    let layout = renderer.layout_text(&TextRequest::new("abc")).unwrap();
    let mut face = Quad::new([2., 2., 56., 28.], [0.3, 0.1, 0.6, 0.9]);
    face.radii = [5.; 4];
    face.clip = Some([4.25, 2., 51.5, 26.]);
    face.clip_antialias = true;
    let marker = Quad::new([17., 5., 6., 20.], [1., 0.2, 0.5, 0.4]);
    let label = |x| Draw::Text(TextRun::new(&layout, [x, 5.], [0.2, 0.4, 0.8, 0.9]));
    let items = [
        Draw::Quad(&face),
        label(5.),
        Draw::Quad(&marker),
        label(26.),
    ];
    let draw = |renderer: &mut Renderer| {
        renderer
            .render_items(&items, [64, 32], [0.; 4], 0.)
            .unwrap()
    };
    let joined = draw(&mut renderer);
    assert_eq!(renderer.batch_stats().draw_calls, 1);
    assert_eq!(renderer.batch_stats().glyph_draw_calls, 1);
    renderer.force_general_pipelines(true);
    assert_eq!(draw(&mut renderer), joined);
    assert_eq!(renderer.batch_stats().glyph_draw_calls, 0);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn interior_clip_matches_reference_pixels() {
    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    for general in [false, true] {
        renderer.force_general_pipelines(general);
        for (aa, rounded, contour) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, false, true),
            (true, true, true),
        ] {
            for clip in [
                [0., 0., 96., 80.],
                [4.25, 5.75, 75.5, 60.25],
                [15.25, 8.5, 20.5, 40.25],
            ] {
                let quads: Vec<_> = (0..8)
                    .map(|i| {
                        let mut q = crate::Quad::new(
                            [8.25 + i as f32 * 8., 12.5, 18.25, 33.75],
                            [0.2, 0.6, 0.9, 0.6],
                        );
                        if contour {
                            q.radii = [7.; 4];
                            q.shadow_smoothing = 1.;
                        } else {
                            q.radii = [0., 3., 7., 9.];
                        }
                        q.clip = Some(clip);
                        if rounded {
                            q.clip_radii = [36.; 4];
                        }
                        q.clip_antialias = aa;
                        q
                    })
                    .collect();
                renderer.profile_no_clip_skip = true;
                let reference = renderer
                    .render(&quads, [96, 80], [0.1, 0.2, 0.3, 1.], 0.)
                    .unwrap();
                assert_eq!(renderer.batch_stats().clip_coverage_skips, 0);
                renderer.profile_no_clip_skip = false;
                let actual = renderer
                    .render(&quads, [96, 80], [0.1, 0.2, 0.3, 1.], 0.)
                    .unwrap();
                if rounded || contour {
                    assert_eq!(renderer.batch_stats().clip_coverage_skips, 0);
                } else if clip[0] == 0. {
                    assert_eq!(renderer.batch_stats().clip_coverage_skips, 8);
                }
                assert_eq!(
                    actual, reference,
                    "general={general} aa={aa} rounded={rounded} contour={contour} clip={clip:?}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn abandoned_prepared_frames_preserve_partial_damage_and_pixels() {
    use super::*;
    use plico_renderer::Scene;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let size = [128, 128];
    let background = [0., 0., 0., 1.];
    let baseline = Scene::new();
    renderer
        .render_scene(&baseline, size, background, true)
        .unwrap();
    let probe = renderer
        .prepare_scene_frame(&baseline, size, background)
        .unwrap();
    assert!(renderer.prepared_frame_unchanged(&probe, true));
    assert!(!renderer.prepared_frame_unchanged(&probe, false));
    let other_background = renderer
        .prepare_scene_frame(&baseline, size, [1.; 4])
        .unwrap();
    assert!(!renderer.prepared_frame_unchanged(&other_background, true));
    assert!(!renderer.skip_unchanged_prepared_frame(&other_background, true));
    assert!(!renderer.skip_unchanged_prepared_frame(&probe, false));
    assert!(renderer.scene_damage_coverage(size) > 0.);
    assert!(renderer.skip_unchanged_prepared_frame(&probe, true));
    assert_eq!(renderer.scene_damage_coverage(size), 0.);
    renderer.invalidate_scene_damage();
    assert!(!renderer.prepared_frame_unchanged(&probe, true));
    assert!(!renderer.skip_unchanged_prepared_frame(&probe, true));
    renderer
        .render_scene(&baseline, size, background, true)
        .unwrap();
    let mut abandoned = Scene::new();
    abandoned.fill(
        peniko::Fill::NonZero,
        kurbo::Affine::IDENTITY,
        peniko::Color::WHITE,
        None,
        &kurbo::Rect::new(0., 0., 128., 128.),
    );
    drop(
        renderer
            .prepare_scene_frame(&abandoned, size, [1.; 4])
            .unwrap(),
    );
    assert!(
        renderer
            .plan_scene_frame(&baseline, size, background, true)
            .unwrap()
            .unchanged(),
        "a prepared but unplanned frame must not alter retained history/background"
    );
    let mut latest = Scene::new();
    latest.fill(
        peniko::Fill::NonZero,
        kurbo::Affine::IDENTITY,
        peniko::Color::from_rgb8(255, 0, 0),
        None,
        &kurbo::Rect::new(8., 8., 20., 20.),
    );
    let prepared = renderer
        .prepare_scene_frame(&latest, size, background)
        .unwrap();
    let plan = renderer.plan_prepared_frame(prepared, true);
    let coverage = renderer.scene_damage_coverage(size);
    assert!(coverage > 0. && coverage < 0.1, "coverage {coverage}");
    let encoder = renderer.encode_scene_plan(plan).unwrap();
    let actual = renderer.read_frame(encoder, size).unwrap();
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    assert_eq!(
        actual,
        reference
            .render_scene(&latest, size, background, false)
            .unwrap()
    );
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn stable_native_raster_windows_preserve_clipped_gpu_pixels() {
    use super::*;
    use crate::image::premultiplied_rgba;
    use crate::{Draw, image::ImageQuad, native_raster_window::cache_window};
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let ink = [0., 0., 1024., 64.];
    let visible = [160., 8., 224., 48.];
    let window = cache_window(ink, visible);
    assert_ne!(window, ink);
    let make_image = |rect: [f64; 4], ratio: f32, shift: f32| {
        let [left, top, right, bottom] = rect.map(|v| v as u32);
        let pixels = (top..bottom)
            .flat_map(|y| {
                (left..right).flat_map(move |x| {
                    // Stable native-pixel coordinates, including translucent edges.
                    let a = ((x * 13 + y * 7) % 128 + 128) as u8;
                    [((x * 3) % 128) as u8, ((y * 5) % 128) as u8, 30, a]
                })
            })
            .collect::<Vec<_>>();
        let mut quad = Quad::new(
            [
                left as f32 * ratio - 130. + shift,
                top as f32 * ratio + 5. + shift,
                (right - left) as f32 * ratio,
                (bottom - top) as f32 * ratio,
            ],
            [1.; 4],
        );
        quad.clip = Some([
            visible[0] as f32 * ratio - 130. + shift,
            visible[1] as f32 * ratio + 5. + shift,
            (visible[2] - visible[0]) as f32 * ratio,
            (visible[3] - visible[1]) as f32 * ratio,
        ]);
        ImageQuad::new(
            quad,
            premultiplied_rgba([right - left, bottom - top], pixels),
        )
    };
    for ratio in [0.75, 1., 1.25] {
        for shift in [0., 0.25, 0.5, 0.75] {
            let full = make_image(ink, ratio, shift);
            let cached = make_image(window, ratio, shift);
            let expected = renderer
                .render_items(&[Draw::Image(&full)], [256, 128], [0.; 4], 0.)
                .unwrap();
            let actual = renderer
                .render_items(&[Draw::Image(&cached)], [256, 128], [0.; 4], 0.)
                .unwrap();
            assert!(
                actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 1),
                "bitmap window changed GPU coverage/sampling at {ratio} / {shift}"
            );
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn coverage_masks_use_one_gpu_byte_per_pixel_without_aliasing_rgba_images() {
    use crate::Draw;
    use crate::image::premultiplied_rgba;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let image = premultiplied_rgba([2, 1], vec![10, 20, 30, 40, 50, 60, 70, 80]);
    renderer
        .images
        .get_mask(
            &renderer.device,
            &renderer.queue,
            &renderer.atlas_texture.layout,
            &image,
        )
        .unwrap();
    assert_eq!(renderer.image_cache_stats().1, 2);
    renderer
        .images
        .get(
            &renderer.device,
            &renderer.queue,
            &renderer.atlas_texture.layout,
            &image,
            &crate::image::ImageSampling {
                quality: peniko::ImageQuality::Low,
                extend: [peniko::Extend::Pad; 2],
                mipmaps: false,
                sample_mips: false,
            }
            .binding_key(&image),
        )
        .unwrap();
    assert_eq!(
        (
            renderer.image_cache_stats().0,
            renderer.image_cache_stats().1
        ),
        (2, 10)
    );

    // A wide mask bypasses the atlas and exercises the direct R8 upload.
    let width = 130;
    let alpha: Vec<_> = (0..width).map(|i| (i * 17) as u8).collect();
    let rect = [0., 0., width as f32, 1.];
    let rgba = crate::mask::CoverageMask {
        rect,
        image: premultiplied_rgba([width, 1], crate::coverage_pixels::expand_white(&alpha)),
    };
    let coverage = crate::mask::CoverageMask {
        rect,
        image: crate::mask::CoveragePixels::new(alpha.clone(), width, 1),
    };
    let fill = crate::Quad::new(rect, [1., 0., 0., 1.]);
    let render = |renderer: &mut Renderer, mask| {
        renderer
            .render_items(&[mask, Draw::Quad(&fill)], [width, 1], [0.; 4], 0.)
            .unwrap()
    };
    let expected = render(&mut renderer, Draw::SetMask(&rgba));
    let actual = render(&mut renderer, Draw::SetCoverage(&coverage));
    assert_eq!(actual, expected);
    assert!(
        actual
            .as_chunks::<4>()
            .0
            .iter()
            .zip(alpha)
            .all(|(rgba, alpha)| { rgba[0].abs_diff(alpha) <= 1 && rgba[3].abs_diff(alpha) <= 1 })
    );
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn texture_count_pressure_preserves_large_image_uploads() {
    use crate::image::premultiplied_rgba;

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let make_image =
        |side| premultiplied_rgba([side, side], vec![255; side as usize * side as usize * 4]);
    let photo = make_image(512);
    let masks: Vec<_> = (0..256).map(|_| make_image(1)).collect();
    let binding = crate::image::ImageSampling {
        quality: peniko::ImageQuality::Low,
        extend: [peniko::Extend::Pad; 2],
        mipmaps: false,
        sample_mips: false,
    }
    .binding_key(&photo);
    let device = &renderer.device;
    let queue = &renderer.queue;
    let layout = &renderer.atlas_texture.layout;
    renderer
        .images
        .get(device, queue, layout, &photo, &binding)
        .unwrap();
    for mask in &masks {
        renderer
            .images
            .get_mask(device, queue, layout, mask)
            .unwrap();
    }

    let (count, bytes, uploads, _) = renderer.images.stats();
    assert_eq!(count, 256);
    assert_eq!(bytes, photo.data.data().len() + 255);
    renderer
        .images
        .get(device, queue, layout, &photo, &binding)
        .unwrap();
    assert_eq!(renderer.images.stats().2, uploads);
}

use super::*;
#[test]
#[ignore = "requires timestamp queries on a working wgpu adapter"]
fn frame_timing_reports_color_backdrop_and_foreground_in_one_sample() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };

    let instance = wgpu::Instance::new(crate::instance_descriptor());
    let mut renderer = pollster::block_on(Renderer::new_compatible(&instance, None, true)).unwrap();
    if !crate::mipmap::MipGenerator::supported(&renderer.device) {
        return;
    }
    renderer.gpu_timer = gpu_timer::GpuTimer::new(&renderer.device, true);
    let mut scene = Scene::new();
    for sigma in [2., 5.] {
        scene.push_layer(
            peniko::Compose::SrcOver,
            1.,
            Affine::IDENTITY,
            &Rect::new(4., 4., 36., 28.),
            Some(GaussianBlur {
                sigma,
                edge: BlurEdge::Transparent,
            }),
        );
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &Rect::new(4., 4., 18., 24.),
        );
        scene.pop_layer();
    }
    let source = plico_renderer::ShaderEffectSource::with_backdrop(
        "fn plico_effect(uv:vec2f)->vec4f { return plico_backdrop_at(uv); }",
        true,
    )
    .unwrap();
    let mut text = plico_renderer::TextContext::new();
    let mut paint = plico_renderer::widget::PaintContext::new(32., 32., 1., &mut text);
    paint.draw_shader_effect(
        plico_renderer::ShaderEffectId::new(),
        source,
        0.,
        Vec::<f32>::new().into(),
    );
    scene.append_scene(paint.finish(), Affine::IDENTITY);
    let timed = renderer
        .render_scene(&scene, [48, 40], [0.; 4], false)
        .unwrap();
    let sample = renderer.take_gpu_stage_sample().unwrap();
    assert_eq!(sample.foreground.len(), 2);
    assert_eq!(sample.omitted_foreground, 0);
    assert_eq!(sample.omitted_other, 0);
    assert_eq!(sample.root_color.count, 2);
    assert_eq!(sample.isolated_color.count, 2);
    assert_eq!(
        u64::from(sample.root_color.count + sample.isolated_color.count),
        renderer.frame_budget().passes
    );
    if let Some(backdrop) = sample.backdrop {
        assert_eq!(backdrop.count, 1);
        assert!(backdrop.elapsed_ms > 0.);
    }
    assert_eq!(
        sample.root_backdrop_draw.is_some(),
        renderer
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES)
    );
    if let Some(draw) = sample.root_backdrop_draw {
        assert_eq!(draw.count, 1);
        assert!(draw.elapsed_ms <= sample.frame_ms);
    }
    assert_eq!(sample.foreground[0].sigma, 2.);
    assert_eq!(sample.foreground[1].sigma, 5.);
    assert!(sample.foreground.iter().all(|layer| layer.elapsed_ms > 0.));
    let elapsed: f64 = sample.foreground.iter().map(|layer| layer.elapsed_ms).sum();
    assert!(elapsed <= sample.frame_ms);
    assert!(renderer.take_gpu_stage_sample().is_none());
    renderer.gpu_timer = None;
    let untimed = renderer
        .render_scene(&scene, [48, 40], [0.; 4], false)
        .unwrap();
    assert_eq!(timed, untimed);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn animated_transparent_blur_reuses_nearby_layer_sizes_without_bleeding() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    // Exercise both allocation plans with the same driver and animated clip.
    renderer.in_place_foreground_blur = true;
    renderer.force_layer_repaint = true;
    separate.in_place_foreground_blur = false;
    separate.force_layer_repaint = true;
    let mut previous = None;
    for width in 25..=28 {
        let mut scene = Scene::new();
        scene.push_layer(
            peniko::Compose::SrcOver,
            1.,
            Affine::IDENTITY,
            &Rect::new(4., 4., 4. + f64::from(width), 28.),
            Some(GaussianBlur {
                sigma: 2.,
                edge: BlurEdge::Transparent,
            }),
        );
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &Rect::new(4., 4., 36., 28.),
        );
        scene.pop_layer();
        let rgba = renderer
            .render_scene(&scene, [48, 40], [0.; 4], false)
            .unwrap();
        assert_eq!(
            rgba,
            separate
                .render_scene(&scene, [48, 40], [0.; 4], false)
                .unwrap()
        );
        let alpha = |x: u32, y: u32| rgba[((y * 48 + x) * 4 + 3) as usize];
        assert_eq!(alpha(16, 16), 255);
        assert_eq!(alpha(4 + width, 16), 0);
        let budget = renderer.frame_budget();
        assert!(budget.foreground_filter_pixels > 0);
        assert_eq!(
            budget.foreground_filter_samples,
            budget.foreground_filter_pixels * 17
        );
        let layer = renderer.layer_pool.iter().flatten().next().unwrap();
        let (blur, sampled_image) = layer.blur.as_ref().unwrap();
        assert_eq!(blur.output, layer.target.texture);
        assert!(std::rc::Rc::ptr_eq(sampled_image, &layer.image));
        let [width, height] = layer.target.size.map(u64::from);
        assert_eq!(renderer.layer_frame_bytes(), width * height * 8);
        assert_eq!(separate.layer_frame_bytes(), width * height * 12);
        let stats = renderer.layer_pool_stats();
        if let Some(allocations) = previous {
            assert_eq!((stats.allocations, stats.filter_allocations), allocations);
        }
        previous = Some((stats.allocations, stats.filter_allocations));
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn isolated_blur_damage_includes_changes_in_the_sampling_halo() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut full = pollster::block_on(Renderer::new()).unwrap();
    let size = [128, 96];
    let make = |x: f64, clip: Rect| {
        let mut scene = Scene::new();
        scene.push_layer(
            peniko::Compose::SrcOver,
            1.,
            Affine::IDENTITY,
            &clip,
            Some(GaussianBlur {
                sigma: 3.,
                edge: BlurEdge::Transparent,
            }),
        );
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &Rect::new(x, 20., x + 4., 40.),
        );
        scene.pop_layer();
        scene
    };
    let clip = Rect::new(20., 16., 58., 48.);
    let a = make(14., clip);
    let first = renderer.render_scene(&a, size, [0.; 4], true).unwrap();
    assert_eq!(
        renderer.render_scene(&a, size, [0.; 4], true).unwrap(),
        first
    );
    assert_eq!(renderer.scene_damage_coverage(size), 0.);
    for changed in [
        make(12., clip),
        make(13., clip + kurbo::Vec2::new(1., 2.)),
        Scene::new(),
    ] {
        let image = renderer
            .render_scene(&changed, size, [0.; 4], true)
            .unwrap();
        assert_ne!(image, first);
        assert!(renderer.scene_damage_coverage(size) > 0.);
        assert!(renderer.scene_damage_coverage(size) < 0.25);
        assert_eq!(
            image,
            full.render_scene(&changed, size, [0.; 4], false).unwrap()
        );
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn transparent_blur_bounds_follow_ink_without_clipping_offscreen_samples() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let make = |edge, opacity| {
        let mut scene = Scene::new();
        scene.push_layer(
            peniko::Compose::SrcOver,
            opacity,
            Affine::IDENTITY,
            &Rect::new(0., 0., 240., 180.),
            Some(GaussianBlur { sigma: 8., edge }),
        );
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::from_rgba8(240, 96, 64, 191),
            None,
            &Rect::new(-14.5, 53.25, 5.25, 68.75),
        );
        scene.pop_layer();
        scene
    };
    let size = [240, 180];
    let bounded = renderer
        .render_scene(&make(BlurEdge::Transparent, 1.), size, [0.; 4], false)
        .unwrap();
    let bounded_bytes = renderer.layer_frame_bytes();
    assert!(bounded[(53 * 240) * 4 + 3] > 0);
    // The uncropped clamp target already has transparent pixels at its
    // outermost edge, so both edge modes have the same effective samples.
    let full = renderer
        .render_scene(&make(BlurEdge::Clamp, 1.), size, [0.; 4], false)
        .unwrap();
    assert_eq!(bounded, full);
    assert!(bounded_bytes * 4 < renderer.layer_frame_bytes());
    let hidden = renderer
        .render_scene(&make(BlurEdge::Transparent, 0.), size, [0.; 4], false)
        .unwrap();
    assert!(hidden.iter().all(|value| *value == 0));
    assert_eq!(renderer.layer_frame_bytes(), 0);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn accepted_material_replacement_invalidates_layers_and_damage_but_rejection_does_not() {
    use plico_renderer::Scene;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut scene = Scene::new();
    scene.push_layer(
        peniko::Compose::Plus,
        0.5,
        kurbo::Affine::IDENTITY,
        &kurbo::Rect::new(0., 0., 16., 16.),
        None,
    );
    scene.fill(
        peniko::Fill::NonZero,
        kurbo::Affine::IDENTITY,
        peniko::Color::WHITE,
        None,
        &kurbo::Rect::new(0., 0., 16., 16.),
    );
    scene.pop_layer();
    let original = renderer
        .render_scene(&scene, [32, 32], [0.; 4], true)
        .unwrap();
    assert_eq!(
        renderer
            .render_scene(&scene, [32, 32], [0.; 4], true)
            .unwrap(),
        original
    );
    assert_eq!(renderer.scene_damage_coverage([32, 32]), 0.);
    let layers = renderer.layer_pool_stats();
    assert!(layers.entries > 0);
    let compilations = renderer.pipeline_compilations();
    assert!(pollster::block_on(renderer.set_material("invalid WGSL")).is_err());
    assert!(!pollster::block_on(renderer.set_material(DEFAULT_MATERIAL)).unwrap());
    assert_eq!(renderer.layer_pool_stats().entries, layers.entries);
    assert_eq!(renderer.pipeline_compilations(), compilations);
    assert_eq!(
        renderer
            .render_scene(&scene, [32, 32], [0.; 4], true)
            .unwrap(),
        original
    );
    assert_eq!(renderer.scene_damage_coverage([32, 32]), 0.);
    assert!(
        pollster::block_on(
            renderer.set_material("fn plico_material(m: Material)->vec4f {return m.color;}")
        )
        .unwrap()
    );
    assert_eq!(renderer.layer_pool_stats().entries, 0);
    assert!(renderer.plus_pipeline.is_none());
    assert_eq!(
        renderer
            .render_scene(&scene, [32, 32], [0.; 4], true)
            .unwrap(),
        original
    );
    assert_eq!(renderer.scene_damage_coverage([32, 32]), 1.);
    assert!(renderer.layer_pool_stats().allocations > layers.allocations);
    assert!(renderer.plus_pipeline.is_some());
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn cpu_mip_fallback_matches_gpu_for_borrowed_and_converted_uploads() {
    use peniko::{Blob, ImageAlphaType, ImageData, ImageFormat};
    use std::sync::Arc;
    let mut gpu = pollster::block_on(Renderer::new()).unwrap();
    let mut cpu = pollster::block_on(Renderer::new()).unwrap();
    cpu.images.force_cpu_mips();
    for format in [ImageFormat::Rgba8, ImageFormat::Bgra8] {
        for alpha in [ImageAlphaType::Alpha, ImageAlphaType::AlphaPremultiplied] {
            let source: Vec<u8> = (0..65 * 67)
                .flat_map(|i| {
                    let mut pixel = [((i * 13) % 128) as u8, 20, 3, 128];
                    if format == ImageFormat::Bgra8 {
                        pixel.swap(0, 2);
                    }
                    pixel
                })
                .collect();
            let image = crate::image::ImageQuad {
                quality: peniko::ImageQuality::High,
                ..crate::image::ImageQuad::new(
                    Quad::new([0., 0., 7., 5.], [1.; 4]),
                    ImageData {
                        data: Blob::new(Arc::new(source)),
                        width: 65,
                        height: 67,
                        format,
                        alpha_type: alpha,
                    },
                )
            };
            let expected = cpu
                .render_items(&[crate::Draw::Image(&image)], [7, 5], [0.; 4], 0.)
                .unwrap();
            let actual = gpu
                .render_items(&[crate::Draw::Image(&image)], [7, 5], [0.; 4], 0.)
                .unwrap();
            assert!(
                actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 3),
                "{format:?} {alpha:?}"
            );
            assert!(
                actual
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| pixel[3] == 128)
            );
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn gpu_mip_levels_match_cpu_area_reference_and_preserve_premultiplication() {
    let renderer = pollster::block_on(Renderer::new()).unwrap();
    assert!(crate::mipmap::MipGenerator::supported(&renderer.device));
    let generator = crate::mipmap::MipGenerator::new(&renderer.device);
    for size in [[64u32, 64u32], [65, 67], [257, 193], [1, 129], [3, 1]] {
        let source: Vec<u8> = (0..size[0] * size[1])
            .flat_map(|i| {
                let alpha = (i % 251) as u8;
                [
                    ((i * 17) % (u32::from(alpha) + 1)) as u8,
                    alpha / 2,
                    0,
                    alpha,
                ]
            })
            .collect();
        let levels = 32 - size[0].max(size[1]).leading_zeros();
        let texture = crate::texture::create_2d(
            &renderer.device,
            Some("mip CPU oracle"),
            crate::texture::extent_2d(size),
            levels,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
        );
        renderer.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &source,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(size[0] * 4),
                rows_per_image: None,
            },
            texture.size(),
        );
        let mut mip_encoder = renderer.device.create_command_encoder(&Default::default());
        generator.encode(&renderer.device, &mut mip_encoder, &texture);
        renderer.queue.submit([mip_encoder.finish()]);
        let mut previous_gpu = source.clone();
        let mut reference = source;
        let mut previous_size = size;
        for level in 1..levels {
            let target = [(size[0] >> level).max(1), (size[1] >> level).max(1)];
            let pitch = (target[0] * 4).div_ceil(256) * 256;
            let buffer = renderer.device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(pitch) * u64::from(target[1]),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = renderer.device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: level,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(pitch),
                        rows_per_image: None,
                    },
                },
                wgpu::Extent3d {
                    width: target[0],
                    height: target[1],
                    depth_or_array_layers: 1,
                },
            );
            renderer.queue.submit([encoder.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |result| {
                    tx.send(result).unwrap();
                });
            renderer
                .device
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            rx.recv().unwrap().unwrap();
            let mapped = buffer.slice(..).get_mapped_range().unwrap();
            let actual: Vec<u8> = mapped
                .chunks_exact(pitch as usize)
                .flat_map(|row| row[..target[0] as usize * 4].iter().copied())
                .collect();
            let step = crate::image::area_reduce(&previous_gpu, previous_size, target);
            reference = crate::image::area_reduce(&reference, previous_size, target);
            assert!(
                actual.iter().zip(&step).all(|(a, b)| a.abs_diff(*b) <= 1),
                "step {size:?} level {level}"
            );
            assert!(
                actual
                    .iter()
                    .zip(&reference)
                    .all(|(a, b)| a.abs_diff(*b) <= 3),
                "chain {size:?} level {level}"
            );
            for pixel in actual.as_chunks::<4>().0 {
                assert!(pixel[..3].iter().all(|c| *c <= pixel[3]));
            }
            previous_gpu = actual;
            previous_size = target;
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn mip_uploads_remain_retryable_and_join_the_frame_submission() {
    use crate::image::premultiplied_rgba;
    use crate::{Draw, image::ImageQuad};

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    assert!(crate::mipmap::MipGenerator::supported(&renderer.device));
    let mut image = ImageQuad::new(
        Quad::new([0., 0., 16., 16.], [1.; 4]),
        premultiplied_rgba([65, 67], vec![128; 65 * 67 * 4]),
    );
    image.quality = peniko::ImageQuality::Low;
    renderer
        .render_items(&[Draw::Image(&image)], [32, 32], [0.; 4], 0.)
        .unwrap();
    assert_eq!(renderer.frame_budget().command_buffers, 1);
    let uploads = renderer.image_cache_stats().2;
    image.quality = peniko::ImageQuality::Medium;
    let draws = [Draw::Image(&image)];

    let abandoned = renderer
        .encode_frame(&draws, [32, 32], [0.; 4], 0.)
        .unwrap();
    assert_eq!(renderer.images.pending_mip_count(), 1);
    assert_eq!(renderer.image_cache_stats().2, uploads);
    assert!(!renderer.frame_prefix_commands.is_empty());
    renderer.frame_prefix_commands.clear();
    drop(abandoned);

    let retry = renderer
        .encode_frame(&draws, [32, 32], [0.; 4], 0.)
        .unwrap();
    assert_eq!(renderer.images.pending_mip_count(), 1);
    assert!(!renderer.frame_prefix_commands.is_empty());
    let pixels = renderer.read_frame(retry, [32, 32]).unwrap();
    assert_eq!(pixels.len(), 32 * 32 * 4);
    assert_eq!(renderer.images.pending_mip_count(), 0);
    assert_eq!(renderer.frame_budget().submissions, 1);
    assert_eq!(renderer.frame_budget().command_buffers, 2);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn interior_damage_filters_out_nonintersecting_ring_strips_before_upload() {
    let size = [1024, 720];
    let background = [0.03, 0.04, 0.06, 1.];
    let mut ring = Quad::new([20., 20., 984., 680.], [0.; 4]);
    ring.radii = [48.; 4];
    ring.border_width = 2.;
    ring.border_color = [0.25, 0.63, 1., 0.85];
    let old = Quad::new([480., 340., 16., 16.], [1., 0., 0., 1.]);
    let new = Quad::new([480., 340., 16., 16.], [0., 1., 0., 1.]);
    let mut partial = pollster::block_on(Renderer::new()).unwrap();
    partial
        .render_items(
            &[crate::Draw::Quad(&ring), crate::Draw::Quad(&old)],
            size,
            background,
            0.,
        )
        .unwrap();
    let updated = [crate::Draw::Quad(&ring), crate::Draw::Quad(&new)];
    let encoder = partial
        .encode_frame_regions(
            DrawSource::Borrowed(&updated),
            size,
            background,
            0.,
            Some(&[[478, 338, 20, 20]]),
        )
        .unwrap();
    let actual = partial.read_frame(encoder, size).unwrap();
    assert_eq!(partial.batch_stats.ring_split_quads, 1);
    assert_eq!(partial.batch_stats.instances, 1);
    assert_eq!(partial.batch_stats.draw_calls, 1);

    let mut oracle = pollster::block_on(Renderer::new()).unwrap();
    let expected = oracle.render_items(&updated, size, background, 0.).unwrap();
    assert_eq!(actual, expected);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn readback_trim_preserves_target_and_recreates_only_for_capture() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    assert_eq!(renderer.target_storage_bytes(), (0, 0));
    let quad = Quad::new([0., 0., 17., 19.], [1., 0., 0., 1.]);
    let expected = renderer.render(&[quad], [17, 19], [0.; 4], 0.).unwrap();
    assert_eq!(renderer.target_storage_bytes(), (17 * 19 * 4, 256 * 19));
    let view = renderer.target.as_ref().unwrap().view.clone();
    renderer.trim_readback_buffer();
    assert_eq!(renderer.target_storage_bytes(), (17 * 19 * 4, 0));
    let encoder = renderer
        .encode_frame(&[crate::Draw::Quad(&quad)], [17, 19], [0.; 4], 0.)
        .unwrap();
    renderer.queue.submit([encoder.finish()]);
    assert_eq!(renderer.target_storage_bytes(), (17 * 19 * 4, 0));
    assert_eq!(renderer.target.as_ref().unwrap().view, view);
    assert_eq!(
        renderer.render(&[quad], [17, 19], [0.; 4], 0.).unwrap(),
        expected
    );
    assert_eq!(renderer.target_storage_bytes(), (17 * 19 * 4, 256 * 19));
    renderer.trim_readback_buffer();
    renderer.trim_readback_buffer();
    assert_eq!(renderer.target_storage_bytes().1, 0);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn cache_trim_dispatches_completed_work_and_preserves_retained_pixels() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let quad = Quad::new([0., 0., 8., 8.], [1., 0., 0., 1.]);
    // Readback has already waited for this submission, so no sleeps or
    // timing assumptions are needed to observe its completion callback.
    let expected = renderer.render(&[quad], [16, 16], [0.; 4], 0.).unwrap();
    let target = renderer.target.as_ref().unwrap().view.clone();
    let completed = Arc::new(AtomicBool::new(false));
    let notify = completed.clone();
    renderer
        .queue
        .on_submitted_work_done(move || notify.store(true, Ordering::SeqCst));
    assert!(!completed.load(Ordering::SeqCst));
    renderer.trim_caches().unwrap();
    assert!(
        completed.load(Ordering::SeqCst),
        "trim must process completed submission callbacks"
    );
    assert_eq!(renderer.target.as_ref().unwrap().view, target);
    assert_eq!(renderer.target_storage_bytes().1, 0);
    assert_eq!(renderer.instance_storage_bytes().1, 0);
    let (size, pixels) = renderer.read_retained_rgba().unwrap().unwrap();
    assert_eq!(size, [16, 16]);
    assert_eq!(pixels, expected);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn geometry_trim_releases_peak_capacity_preserves_pixels_and_keeps_pipelines_hot() {
    use plico_renderer::Scene;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let startup = renderer.instances.clone();
    let mut scene = Scene::new();
    for _ in 0..1024 {
        scene.fill(
            peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &kurbo::Rect::new(1., 1., 8., 8.),
        );
    }
    let size = [16, 16];
    let expected = renderer.render_scene(&scene, size, [0.; 4], true).unwrap();
    let baseline_bytes = INITIAL_INSTANCE_CAPACITY as u64 * std::mem::size_of::<Instance>() as u64;
    assert!(renderer.instance_storage_bytes().0 > baseline_bytes);
    assert!(renderer.instance_storage_bytes().1 > 0);
    let compilations = renderer.pipeline_compilations();
    let plan = renderer
        .plan_scene_frame(&scene, size, [0.; 4], false)
        .unwrap();
    let encoder = renderer.encode_scene_plan(plan).unwrap();
    let target = renderer.target.as_ref().unwrap().view.clone();
    renderer.trim_geometry_buffers();
    assert_eq!(
        renderer.instances, startup,
        "trim must not allocate on idle"
    );
    assert_eq!(renderer.instance_storage_bytes(), (baseline_bytes, 0));
    assert_eq!(renderer.target.as_ref().unwrap().view, target);
    assert!(
        renderer
            .plan_scene_frame(&scene, size, [0.; 4], true)
            .unwrap()
            .unchanged()
    );
    // Replacing the renderer's buffer cannot invalidate an encoder that
    // already captured the old buffer and has not been submitted yet.
    assert_eq!(renderer.read_frame(encoder, size).unwrap(), expected);
    let baseline_buffer = renderer.instances.clone();
    renderer.trim_geometry_buffers();
    assert_eq!(
        renderer.instances, baseline_buffer,
        "repeated trim must not reallocate the startup buffer"
    );
    assert_eq!(renderer.instance_storage_bytes(), (baseline_bytes, 0));
    assert_eq!(
        renderer.render_scene(&scene, size, [0.; 4], false).unwrap(),
        expected
    );
    assert!(renderer.instance_storage_bytes().0 > baseline_bytes);
    assert_eq!(renderer.pipeline_compilations(), compilations);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn direct_vertex_upload_does_not_grow_the_copy_destination() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut scene = plico_renderer::Scene::new();
    for x in 0..=INITIAL_INSTANCE_CAPACITY {
        let x = x as f64;
        scene.fill(
            peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &kurbo::Rect::new(x, 0., x + 1., 1.),
        );
    }
    let size = [INITIAL_INSTANCE_CAPACITY as u32 + 1, 1];
    let pixels = renderer.render_scene(&scene, size, [0.; 4], false).unwrap();
    assert!(pixels.iter().all(|&byte| byte == 255));
    if renderer.instance_upload.is_some() {
        assert_eq!(renderer.instances, renderer.startup_instances);
    } else {
        assert!(renderer.capacity > INITIAL_INSTANCE_CAPACITY);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn encoded_layers_release_scene_owners_before_submission_and_after_failure() {
    use kurbo::{Affine, Rect};
    use plico_renderer::Scene;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut scene = Scene::new();
    for alpha in [0.8, 0.7] {
        scene.push_layer(
            peniko::BlendMode::default(),
            alpha,
            Affine::IDENTITY,
            &Rect::new(0., 0., 32., 32.),
            None,
        );
    }
    scene.fill(
        peniko::Fill::NonZero,
        Affine::IDENTITY,
        peniko::Color::WHITE,
        None,
        &Rect::new(4., 4., 20., 20.),
    );
    let source = plico_renderer::ShaderEffectSource::with_backdrop(
        "fn plico_effect(uv:vec2f)->vec4f { return plico_backdrop_at(uv); }",
        true,
    )
    .unwrap();
    let mut text = plico_renderer::TextContext::new();
    let mut paint = plico_renderer::widget::PaintContext::new(32., 32., 1., &mut text);
    paint.draw_shader_effect(
        plico_renderer::ShaderEffectId::new(),
        source,
        0.,
        Vec::<f32>::new().into(),
    );
    scene.append_scene(paint.finish(), Affine::IDENTITY);
    scene.pop_layer();
    scene.pop_layer();
    let expected = renderer
        .render_scene(&scene, [32, 32], [0.; 4], false)
        .unwrap();
    assert_eq!(
        renderer.frame_budget().submissions,
        1,
        "isolated and backdrop-reading child layers share the frame submission"
    );
    let scratch_bytes = renderer
        .layer_pass_scratch
        .iter()
        .map(PassScratch::instance_bytes)
        .collect::<Vec<_>>();
    assert_eq!(scratch_bytes.len(), 2);
    assert!(scratch_bytes.iter().all(|&bytes| bytes > 0));
    assert!(renderer.instance_storage_bytes().1 >= scratch_bytes.iter().sum::<usize>());
    assert_eq!(
        renderer.frame_budget().command_buffers,
        1,
        "isolated and backdrop-reading child layers share the root encoder"
    );
    let budget = renderer.frame_budget();
    assert!(budget.passes >= 2, "root and isolated passes are counted");
    let batches = renderer.batch_stats();
    assert_eq!(batches.layer_color_passes, 2);
    assert_eq!(batches.group_color_resumes, 2);
    assert_eq!(batches.backdrop_color_resumes, 1);
    assert_eq!(
        budget.passes,
        1 + batches.layer_color_passes
            + batches.group_color_resumes
            + batches.backdrop_color_resumes,
    );
    assert!(
        budget.layer_bytes > 0,
        "isolated texture payload is counted"
    );
    assert!(
        budget.backdrop_copies > 0
            && budget.backdrop_textures > 0
            && budget.backdrop_effect_pixels > 0,
        "backdrop copy, physical texture and shaded-pixel work are counted"
    );
    let broken = crate::image::ImageQuad::new(
        Quad::new([0., 0., 1., 1.], [1.; 4]),
        peniko::ImageData {
            data: peniko::Blob::new(std::sync::Arc::new(vec![255u8])),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
            width: 1,
            height: 1,
        },
    );
    for fail in [false, true] {
        let prepared = renderer.prepare_scene(&scene, [32, 32]).unwrap();
        let mut draws = prepared.draws();
        let weak = draws
            .iter()
            .find_map(|draw| match draw {
                crate::Draw::Layer(layer) => Some(std::rc::Rc::downgrade(&layer.scene)),
                _ => None,
            })
            .expect("nested scene must produce an isolated layer");
        if fail {
            draws.push(crate::Draw::Image(&broken));
        }
        let encoder = renderer.encode_frame(&draws, [32, 32], [0.; 4], 0.);
        assert_eq!(encoder.is_err(), fail);
        for scratch in &renderer.layer_pass_scratch {
            assert!(scratch.images.is_empty());
            assert!(scratch.image_slots.is_empty());
            assert!(scratch.backdrops.is_empty());
            assert!(scratch.deferred_layers.is_empty());
        }
        drop(draws);
        drop(prepared);
        renderer.trim_raster_cache();
        assert!(
            weak.upgrade().is_none(),
            "pass-local layer references outlived cache trim (failure={fail})"
        );
        if let Ok(encoder) = encoder {
            // GPU commands own everything needed even after all CPU layer
            // owners were released, before this encoder is submitted.
            assert_eq!(renderer.read_frame(encoder, [32, 32]).unwrap(), expected);
        }
    }
    assert_eq!(
        renderer
            .render_scene(&scene, [32, 32], [0.; 4], false)
            .unwrap(),
        expected
    );
    renderer
        .render_scene(&Scene::new(), [32, 32], [0.; 4], false)
        .unwrap();
    assert_eq!(renderer.occlusion_scratch.len(), 3);
    assert_eq!(
        renderer
            .layer_pass_scratch
            .iter()
            .map(PassScratch::instance_bytes)
            .collect::<Vec<_>>(),
        scratch_bytes
    );
    renderer.trim_geometry_buffers();
    assert!(renderer.layer_pass_scratch.is_empty());
    assert!(renderer.occlusion_scratch.is_empty());
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn encoded_frames_release_temporary_image_owners_on_success_and_failure() {
    use crate::image::premultiplied_rgba;
    use crate::{Draw, image::ImageQuad};
    let instance = wgpu::Instance::new(crate::instance_descriptor());
    let mut renderer = pollster::block_on(Renderer::new_compatible(&instance, None, true)).unwrap();
    let image = ImageQuad::new(
        Quad::new([0., 0., 8., 8.], [1.; 4]),
        premultiplied_rgba([1, 1], vec![255, 0, 0, 255]),
    );
    let pixels = renderer
        .render_items(&[Draw::Image(&image)], [16, 16], [0.; 4], 0.)
        .unwrap();
    assert_eq!(&pixels[..4], &[255, 0, 0, 255]);
    assert!(renderer.pass_scratch.images.is_empty());
    assert!(renderer.pass_scratch.image_slots.is_empty());
    // A second upload fails after the first image has entered the pass table.
    let mut truncated = ImageQuad::new(image.quad, image.image.clone());
    truncated.image.width = 2;
    assert!(
        renderer
            .encode_frame(
                &[Draw::Image(&image), Draw::Image(&truncated)],
                [16, 16],
                [0.; 4],
                0.,
            )
            .is_err()
    );
    assert!(renderer.pass_scratch.images.is_empty());
    assert!(renderer.pass_scratch.image_slots.is_empty());
    assert!(
        renderer.pending_gpu_slot.is_none(),
        "a failed shared encoder must release its timestamp slot"
    );
    assert_eq!(
        renderer
            .render_items(&[Draw::Image(&image)], [16, 16], [0.; 4], 0.)
            .unwrap(),
        pixels
    );
}

#[cfg(feature = "surface")]
#[test]
#[ignore = "requires a working wgpu adapter"]
fn startup_frame_is_complete_before_exposure_without_readback_allocation() {
    use plico_renderer::Scene;
    let mut scene = Scene::new();
    scene.fill(
        peniko::Fill::NonZero,
        kurbo::Affine::IDENTITY,
        peniko::Color::from_rgba8(55, 120, 190, 210),
        None,
        &kurbo::Rect::new(3., 2., 41., 28.).to_rounded_rect(7.),
    );
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    let expected = reference
        .render_scene(&scene, [48, 32], [0.; 4], false)
        .unwrap();
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let plan = renderer
        .plan_scene_frame(&scene, [48, 32], [0.; 4], true)
        .unwrap();
    assert!(!plan.unchanged());
    renderer
        .prepare_present(wgpu::TextureFormat::Bgra8Unorm)
        .unwrap();
    let copy = renderer.prime_scene_plan(plan).unwrap();
    assert_eq!(
        renderer.target_storage_bytes().1,
        0,
        "startup must not allocate screenshot storage"
    );
    assert!(
        renderer.blitter.is_some(),
        "the present pipeline must be ready before exposure"
    );
    let actual = renderer.read_frame(copy, [48, 32]).unwrap();
    assert_eq!(actual, expected);
    assert!(
        renderer
            .plan_scene_frame(&scene, [48, 32], [0.; 4], true)
            .unwrap()
            .unchanged(),
        "startup retains the complete target, not a duplicate image"
    );
}
#[cfg(feature = "surface")]
#[test]
#[ignore = "requires a working wgpu adapter"]
fn failed_acquisition_discards_encoded_work_and_requires_a_fresh_frame() {
    use plico_renderer::Scene;
    let scene = Scene::new();
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    for _ in 0..32 {
        let plan = renderer
            .plan_scene_frame(&scene, [32, 24], [0.2, 0.3, 0.4, 1.], true)
            .unwrap();
        assert!(
            !plan.unchanged(),
            "unsubmitted work is never a retained frame"
        );
        let encoder = renderer.encode_scene_plan(plan).unwrap();
        renderer.abandon_scene_frame(encoder);
        assert_eq!(renderer.target_storage_bytes().1, 0);
    }
    let plan = renderer
        .plan_scene_frame(&scene, [32, 24], [0.2, 0.3, 0.4, 1.], true)
        .unwrap();
    assert!(!plan.unchanged());
    let encoder = renderer.encode_scene_plan(plan).unwrap();
    let actual = renderer.read_frame(encoder, [32, 24]).unwrap();
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    let expected = reference
        .render_scene(&scene, [32, 24], [0.2, 0.3, 0.4, 1.], false)
        .unwrap();
    assert_eq!(
        actual, expected,
        "acquisition recovery matches a fresh complete frame"
    );
    assert!(
        renderer
            .plan_scene_frame(&scene, [32, 24], [0.2, 0.3, 0.4, 1.], true)
            .unwrap()
            .unchanged()
    );
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn trimming_idle_target_releases_storage_and_rebuilds_unchanged_scene_pixels() {
    use plico_renderer::Scene;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut scene = Scene::new();
    scene.fill(
        peniko::Fill::NonZero,
        kurbo::Affine::IDENTITY,
        peniko::Color::from_rgba8(35, 120, 210, 180),
        None,
        &kurbo::Rect::new(7., 9., 112., 83.).to_rounded_rect(15.),
    );
    let size = [128, 96];
    let background = [0.2, 0.3, 0.4, 0.5];
    let before = renderer
        .render_scene(&scene, size, background, false)
        .unwrap();
    assert!(renderer.target_storage_bytes().0 > 0);
    assert!(renderer.target_storage_bytes().1 > 0);
    assert!(
        renderer
            .plan_scene_frame(&scene, size, background, true)
            .unwrap()
            .unchanged()
    );
    let retained = renderer.read_retained_rgba().unwrap().unwrap();
    assert_eq!(retained, (size, before.clone()));
    assert!(
        renderer
            .plan_scene_frame(&scene, size, background, true)
            .unwrap()
            .unchanged(),
        "readback cannot invalidate an otherwise unchanged frame"
    );
    renderer.trim_frame_target();
    assert_eq!(renderer.target_storage_bytes(), (0, 0));
    assert!(renderer.read_retained_rgba().unwrap().is_none());
    assert_eq!(
        renderer.target_storage_bytes(),
        (0, 0),
        "snapshot cannot recreate a trimmed target"
    );
    assert!(
        !renderer
            .plan_scene_frame(&scene, size, background, true)
            .unwrap()
            .unchanged()
    );
    let after = renderer
        .render_scene(&scene, size, background, true)
        .unwrap();
    assert_eq!(after, before);
    assert!(
        renderer
            .plan_scene_frame(&scene, size, background, true)
            .unwrap()
            .unchanged()
    );
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn scene_present_skip_requires_valid_retained_target() {
    use plico_renderer::Scene;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let texture = crate::texture::create_2d(
        &renderer.device,
        None,
        crate::texture::extent_2d([32, 32]),
        1,
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
    );
    let view = texture.create_view(&Default::default());
    let scene = Scene::new();
    let draw = |renderer: &mut Renderer, background| {
        renderer
            .render_scene_to_view(
                &scene,
                [32, 32],
                background,
                true,
                &view,
                wgpu::TextureFormat::Rgba8Unorm,
            )
            .unwrap()
    };
    assert!(draw(&mut renderer, [0.; 4]));
    assert!(!draw(&mut renderer, [0.; 4]));
    renderer.invalidate_scene_damage();
    assert!(draw(&mut renderer, [0.; 4]));
    assert!(draw(&mut renderer, [1.; 4]));
    renderer.render_items(&[], [32, 32], [0.; 4], 0.).unwrap();
    assert!(draw(&mut renderer, [1.; 4]));
    assert!(!draw(&mut renderer, [1.; 4]));
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn gpu_present_preserves_encoded_pixels_on_unorm_and_srgb_targets() {
    let first = pollster::block_on(Renderer::new()).unwrap();
    let second = Renderer::with_pipelines(
        first.adapter.clone(),
        first.device.clone(),
        first.queue.clone(),
        first.pipelines.clone(),
        false,
    );
    let mut renderers = [first, second];
    let mut q = Quad::new([2.25, 3.5, 24., 23.], [0.15, 0.35, 0.65, 0.7]);
    q.radii = [5.; 4];
    q.colors[1] = [0.65, 0.2, 0.1, 0.3];
    let mut previous = [None::<([u32; 2], wgpu::TextureView)>, None];
    for (index, (window, size, format, copy)) in [
        (0, [32, 32], wgpu::TextureFormat::Rgba8Unorm, false),
        (0, [32, 32], wgpu::TextureFormat::Rgba8Unorm, true),
        (0, [64, 48], wgpu::TextureFormat::Rgba8Unorm, true),
        (1, [32, 32], wgpu::TextureFormat::Rgba8Unorm, false),
        (1, [32, 32], wgpu::TextureFormat::Rgba8UnormSrgb, false),
        (0, [32, 32], wgpu::TextureFormat::Rgba8UnormSrgb, false),
        (0, [32, 32], wgpu::TextureFormat::Bgra8Unorm, false),
        (1, [32, 32], wgpu::TextureFormat::Bgra8Unorm, false),
        (0, [32, 32], wgpu::TextureFormat::Bgra8UnormSrgb, false),
        (1, [48, 32], wgpu::TextureFormat::Bgra8UnormSrgb, false),
        (1, [48, 32], wgpu::TextureFormat::Rgba8Unorm, false),
    ]
    .into_iter()
    .enumerate()
    {
        let renderer = &mut renderers[window];
        let previous = &mut previous[window];
        // Changed content catches a stale binding after target replacement.
        q.colors[0][0] = 0.1 + index as f32 * 0.075;
        let expected = renderer.render(&[q], size, [0.; 4], 0.).unwrap();
        let source = renderer.target.as_ref().unwrap().view.clone();
        if let Some((old_size, old_view)) = previous.as_ref() {
            assert_eq!(*old_size == size, *old_view == source);
        }
        *previous = Some((size, source));
        let texture = crate::texture::create_2d(
            &renderer.device,
            Some("present oracle"),
            crate::texture::extent_2d(size),
            1,
            format,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
        );
        let draws = [crate::Draw::Quad(&q)];
        if copy {
            let encoder = renderer.encode_frame(&draws, size, [0.; 4], 0.).unwrap();
            renderer.submit_present_copy(encoder, &texture).unwrap();
        } else {
            renderer
                .render_to_view(
                    &draws,
                    size,
                    [0.; 4],
                    0.,
                    &texture.create_view(&Default::default()),
                    format,
                )
                .unwrap();
        }
        let buffer = renderer.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 256 * u64::from(size[1]),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = renderer.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256),
                    rows_per_image: Some(size[1]),
                },
            },
            wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
        );
        renderer.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            tx.send(r).unwrap();
        });
        renderer
            .device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        rx.recv().unwrap().unwrap();
        let data = buffer.slice(..).get_mapped_range().unwrap();
        for (y, row) in data.as_chunks::<256>().0.iter().enumerate() {
            for (x, pixel) in row[..size[0] as usize * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .enumerate()
            {
                let mut actual: [u8; 4] = *pixel;
                if matches!(
                    format,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
                ) {
                    actual.swap(0, 2);
                }
                for c in 0..4 {
                    assert!(
                        actual[c].abs_diff(expected[(y * size[0] as usize + x) * 4 + c]) <= 1,
                        "{format:?} pixel {x},{y} differs: {actual:?}"
                    );
                }
            }
        }
        drop(data);
        buffer.unmap();
    }
}
#[test]
#[ignore = "requires a working wgpu adapter"]
fn transparent_blur_replays_moving_ink_without_sampling_stale_rows() {
    use kurbo::{Affine, Rect};
    use plico_renderer::{
        Scene,
        filter::{BlurEdge, GaussianBlur},
    };

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    if !crate::mipmap::MipGenerator::supported(&renderer.device) {
        return;
    }
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    let size = [72, 72];
    for y in [2., 9., 3., 12.5] {
        let mut scene = Scene::new();
        scene.push_layer(
            peniko::Compose::SrcOver,
            0.8,
            Affine::IDENTITY,
            &Rect::new(12.5, 28.25, 61.75, 66.),
            Some(GaussianBlur {
                sigma: 12.,
                edge: BlurEdge::Transparent,
            }),
        );
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::from_rgba8(210, 64, 143, 196),
            None,
            &Rect::new(19.25, y, 29.75, y + 19.75),
        );
        scene.pop_layer();
        let pixels = renderer.render_scene(&scene, size, [0.; 4], false).unwrap();
        let prepared = reference.prepare_scene(&scene, size).unwrap();
        let mut draws = prepared.draws();
        let (index, layer) = draws
            .iter()
            .enumerate()
            .find_map(|(index, draw)| match *draw {
                crate::Draw::Layer(layer) => Some((index, layer)),
                _ => None,
            })
            .expect("expected an isolated layer");
        let mut full_layer = layer.clone();
        full_layer.source_ink = None;
        draws[index] = crate::Draw::Layer(&full_layer);
        let expected = reference.render_items(&draws, size, [0.; 4], 0.).unwrap();
        assert!(
            pixels
                .iter()
                .zip(&expected)
                .all(|(a, b)| a.abs_diff(*b) <= 1)
        );
        assert!(pixels.iter().any(|&channel| channel > 0));
        assert!(
            renderer.frame_budget().foreground_filter_pixels
                < reference.frame_budget().foreground_filter_pixels
        );
    }
    assert!(renderer.layer_pool_stats().filter_reuses > 0);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn frame_budget_reports_stages_and_collects_gpu_timestamps() {
    let instance = wgpu::Instance::new(crate::instance_descriptor());
    let mut renderer =
        pollster::block_on(super::Renderer::new_compatible(&instance, None, true)).unwrap();
    let pixels = renderer
        .render_items(&[], [32, 32], [0., 0., 0., 1.], 0.)
        .unwrap();
    assert_eq!(pixels.len(), 32 * 32 * 4);
    let budget = renderer.frame_budget();
    assert_eq!(budget.instances, 0);
    assert_eq!(budget.draw_calls, 0);
    assert_eq!(budget.submissions, 1);
    assert_eq!(budget.command_buffers, 1);
    assert_eq!(budget.upload_bytes, FrameUniform::SIZE);
    assert!((budget.prepare_ms + budget.encode_ms + budget.submit_ms).is_finite());
    if renderer.gpu_timer.is_some() {
        assert!(
            budget.gpu_ms.is_some(),
            "timestamp queries are available but no sample was collected"
        );
    }
    assert_eq!(
        renderer
            .render_items(&[], [32, 32], [0., 0., 0., 1.], 0.)
            .unwrap(),
        pixels,
    );
    assert_eq!(renderer.frame_budget().upload_bytes, 0);
    let red = renderer
        .render_items(&[], [32, 32], [1., 0., 0., 1.], 0.)
        .unwrap();
    assert_eq!(&red[..4], &[255, 0, 0, 255]);
    // A different clear color changes the attachment, not the frame uniform.
    assert_eq!(renderer.frame_budget().upload_bytes, 0);
    renderer
        .render_items(&[], [32, 32], [1., 0., 0., 1.], 1.)
        .unwrap();
    assert_eq!(renderer.frame_budget().upload_bytes, FrameUniform::SIZE);
}

#[cfg(all(feature = "recording", not(target_arch = "wasm32")))]
#[test]
#[ignore = "requires a working wgpu adapter"]
fn recording_readback_preserves_submitted_frames_and_recycles_staging() {
    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    let size = [67, 29]; // Rows require padding in the staging buffer.
    let smaller = [37, 19]; // Reuse the old buffer with a different pitch and extent.
    let first = renderer
        .render_items(&[], size, [1., 0., 0., 1.], 0.)
        .unwrap();
    let readback = renderer.copy_retained_frame(None).unwrap();
    let second = renderer
        .render_items(&[], smaller, [0., 0., 1., 1.], 0.)
        .unwrap();

    let readback = std::thread::spawn(move || {
        assert_eq!(readback.size(), size);
        assert_eq!(readback.read().unwrap(), first);
        readback
    })
    .join()
    .unwrap();

    let next = renderer.copy_retained_frame(Some(readback)).unwrap();
    assert_eq!(next.size(), smaller);
    assert_eq!(next.read().unwrap(), second);
    assert_eq!(
        renderer.read_retained_rgba().unwrap().unwrap(),
        (smaller, second)
    );
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn isolated_color_atlas_matches_separate_passes_with_partial_damage() {
    use kurbo::{Affine, Rect};
    use plico_renderer::Scene;

    let mut batched = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;

    let mut fills = Scene::new();
    for index in 0..160 {
        let x = f64::from(index % 120);
        let y = 70. + f64::from(index / 120);
        fills.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            &Rect::new(x, y, x + 1., y + 1.),
        );
    }
    assert!(fills.is_plain_fill_run());

    for frame in 0..8_u32 {
        // Seed standalone rasters, then let the atlas planner reuse them
        // before testing retained atlas tiles.
        batched.force_separate_layers = frame == 0;
        let mut scene = Scene::new();
        let mut layers = [
            (7., 11., peniko::Color::from_rgba8(210, 101, 12, 190)),
            (22., 17., peniko::Color::from_rgba8(13, 51, 202, 255)),
            (42., 20., peniko::Color::from_rgba8(2, 192, 61, 145)),
        ];
        if frame >= 6 {
            layers.reverse();
        }
        for (x, y, color) in layers {
            let clip = Rect::new(x, y, x + 23., y + 31.);
            scene.push_layer(
                peniko::BlendMode::default(),
                if matches!(frame, 1 | 4) { 0.65 } else { 0.71 },
                Affine::IDENTITY,
                &clip,
                None,
            );
            let nudge = if x == 22. {
                frame.saturating_sub(1).min(2) + u32::from(frame == 7)
            } else {
                frame.saturating_sub(1).min(1)
            };
            let nudge = f64::from(nudge);
            for rect in [
                Rect::new(x - 4., y - 5., x + 13., y + 22.),
                Rect::new(x + 5. + nudge, y + 8., x + 24., y + 36.),
            ] {
                scene.fill(peniko::Fill::NonZero, Affine::IDENTITY, color, None, &rect);
            }
            scene.pop_layer();
            scene.append_cached_scene(fills.clone(), Affine::IDENTITY);
        }
        if frame == 5 {
            let clip = Rect::new(77., 10., 181., 46.);
            scene.push_layer(
                peniko::BlendMode::default(),
                0.71,
                Affine::IDENTITY,
                &clip,
                None,
            );
            for rect in [
                Rect::new(77., 10., 151., 36.),
                Rect::new(108., 24., 181., 46.),
            ] {
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    peniko::Color::from_rgba8(55, 27, 124, 210),
                    None,
                    &rect,
                );
            }
            scene.pop_layer();
        }

        let size = [192, 80];
        let background = [0.4, 0.3, 0.5, 0.6];
        let prepared = batched.prepare_scene(&scene, size).unwrap();
        let draws = DrawSource::Prepared(&prepared);
        let indexed: Vec<_> = draws.layers().map(|(index, _)| index).collect();
        let traversed: Vec<_> = draws
            .iter()
            .enumerate()
            .filter_map(|(index, draw)| matches!(draw, crate::Draw::Layer(_)).then_some(index))
            .collect();
        assert_eq!(indexed.len(), if frame == 5 { 4 } else { 3 });
        assert_eq!(indexed, traversed);

        let expected = separate
            .render_scene(&scene, size, background, frame > 0)
            .unwrap();
        if frame == 3 {
            let unsubmitted = batched
                .plan_scene_frame(&scene, size, background, false)
                .unwrap();
            drop(batched.encode_scene_plan(unsubmitted).unwrap());
            batched.invalidate_scene_damage();
        }
        let actual = batched
            .render_scene(&scene, size, background, frame > 0)
            .unwrap();
        assert_eq!(actual, expected, "frame {frame}");
        let expected_passes = [3, 0, 1, 1, 0, 1, 0, 1][frame as usize];
        assert_eq!(batched.batch_stats().layer_color_passes, expected_passes);
        let clear = batched.batch_stats().layer_atlas_cleared_pixels;
        match frame {
            2 => assert_eq!(clear, 128 * 32),
            3 => assert_eq!(clear, 24 * 32),
            4 => assert_eq!(clear, 0),
            // The wider tile grows the sheet to 256×64. Only that tile's
            // padded area is cleared after copying the retained contents.
            5 => assert_eq!(clear, 112 * 40),
            6 => assert_eq!(clear, 0),
            7 => assert_eq!(clear, 24 * 32),
            _ => {}
        }
    }
    batched.trim_layer_pool();
    assert_eq!(batched.layer_pool_stats().entries, 0);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn continuous_boxes_match_between_specialized_and_general_pipelines() {
    use kurbo::{Affine, Rect, Shape};
    use peniko::{Color, Fill};
    use plico_renderer::{PaintCommand, Scene, style::CornerRadii};

    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    for pipeline in renderer.pipelines.classes.iter() {
        pipeline.wait();
    }
    let mut scene = Scene::new();
    scene.draw_inside_border(
        Affine::IDENTITY,
        Rect::new(8., 8., 96., 64.),
        CornerRadii::uniform(12.),
        1.,
        2.,
        Color::WHITE,
    );
    let PaintCommand::Fill { shape, .. } = &scene.commands[0] else {
        panic!("continuous border uses even-odd coverage");
    };
    assert!(shape.continuous_geometry().is_some());
    let mut path_reference = Scene::new();
    path_reference.fill(
        Fill::EvenOdd,
        Affine::IDENTITY,
        Color::WHITE,
        None,
        &shape.to_path(0.1),
    );
    let size = [104, 72];
    let transparent = [0.; 4];
    let reference = renderer
        .render_scene(&path_reference, size, transparent, false)
        .unwrap();
    let alpha = |pixels: &[u8], x: usize, y: usize| pixels[(y * size[0] as usize + x) * 4 + 3];
    let alpha_mass = |pixels: &[u8]| -> u32 {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| u32::from(pixel[3]))
            .sum()
    };
    let expected = alpha_mass(&reference);
    let specialized = renderer
        .render_scene(&scene, size, transparent, false)
        .unwrap();
    renderer.force_general_pipelines(true);
    let general = renderer
        .render_scene(&scene, size, transparent, false)
        .unwrap();
    assert_eq!(specialized, general);
    assert_eq!(alpha(&specialized, 52, 36), 0);
    assert_eq!(alpha(&specialized, 7, 36), 0);
    assert_eq!(alpha(&specialized, 8, 36), 255);
    assert_eq!(alpha(&specialized, 52, 8), 255);
    assert_eq!(alpha(&specialized, 8, 8), 0);
    assert!(alpha_mass(&specialized).abs_diff(expected) <= expected / 50);

    renderer.force_general_pipelines(false);
    let mut fill = Scene::new();
    fill.draw_box_fill(
        Affine::IDENTITY,
        Rect::new(8., 8., 96., 64.),
        CornerRadii::uniform(12.),
        1.,
        Color::WHITE,
    );
    let filled = renderer
        .render_scene(&fill, size, transparent, false)
        .unwrap();
    assert_eq!(renderer.batch_stats().fill_draw_calls, 1);
    assert_eq!(renderer.batch_stats().image_draw_calls, 0);
    assert_eq!(alpha(&filled, 52, 36), 255);
    assert_eq!(alpha(&filled, 8, 8), 0);

    renderer.force_general_pipelines(true);
    let general_fill = renderer
        .render_scene(&fill, size, transparent, false)
        .unwrap();
    assert_eq!(filled, general_fill);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn continuous_boxes_match_fractional_motion_without_path_uploads() {
    use kurbo::{Affine, Rect};
    use peniko::Color;
    use plico_renderer::{Scene, style::CornerRadii};

    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    let radii = CornerRadii::uniform(4.);
    for (w, h) in [(16., 80.), (80., 16.)] {
        for delta in [0., 0.25, 0.5, 0.75] {
            let mut scene = Scene::new();
            let transform = Affine::translate((8. + delta, 8. + delta));
            scene.draw_box_fill(transform, Rect::new(0., 0., w, h), radii, 1., Color::WHITE);
            let pixels = renderer
                .render_scene(&scene, [96, 96], [0.; 4], false)
                .unwrap();
            assert_eq!(renderer.raster_cache_stats()[0], (0, 0));
            assert_eq!(renderer.batch_stats().image_draw_calls, 0);
            let alpha = |x: usize, y: usize| pixels[(y * 96 + x) * 4 + 3];
            assert_eq!(alpha(8, 8), 0);
            assert_eq!(alpha(16, 16), 255);
            for edge in [alpha(8, 16), alpha(16, 8)] {
                assert!(edge.abs_diff(((1. - delta) * 255.).round() as u8) <= 1);
            }
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn continuous_outer_shadow_excludes_its_face_without_a_mask() {
    use kurbo::{Affine, Rect};
    use peniko::Color;
    use plico_renderer::{Scene, ShadowProfile, corner_shape::corner_shape, style::CornerRadii};

    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    for pipeline in renderer.pipelines.classes.iter() {
        pipeline.wait();
    }
    let face = Rect::new(14., 12., 154., 116.);
    let shadow = face + kurbo::Vec2::new(0., 4.);
    let color = Color::WHITE;
    let profile = ShadowProfile {
        radius: 12.,
        std_dev: 3.,
        corner_smoothing: 1.,
    };
    let size = [169, 139];
    let clear = [0.; 4];

    let mut analytic = Scene::new();
    analytic.draw_outer_rounded_box_shadow(Affine::IDENTITY, face, 12., shadow, color, profile);
    let specialized = renderer
        .render_scene(&analytic, size, clear, false)
        .unwrap();
    assert_eq!(renderer.raster_cache_stats()[0].1, 0);
    assert_eq!(renderer.batch_stats().shadow_draw_calls, 1);
    assert_eq!(renderer.batch_stats().ring_split_quads, 1);
    renderer.force_general_pipelines(true);
    let general = renderer
        .render_scene(&analytic, size, clear, false)
        .unwrap();
    assert_eq!(general, specialized);
    renderer.force_no_ring_splitting(true);
    let whole = renderer
        .render_scene(&analytic, size, clear, false)
        .unwrap();
    assert_eq!(renderer.batch_stats().ring_split_quads, 0);
    assert_eq!(whole, specialized);

    let mut raster = Scene::new();
    let shape = corner_shape(face, CornerRadii::uniform(12.), 1.);
    raster.draw_outer_box_shadow(Affine::IDENTITY, &shape, shadow, color, profile);
    let expected = renderer.render_scene(&raster, size, clear, false).unwrap();
    let alpha = |pixels: &[u8], x, y| pixels[(y * size[0] as usize + x) * 4 + 3];
    assert_eq!(alpha(&specialized, 64, 60), 0);
    assert!(alpha(&specialized, 64, 118) > 0);
    assert_eq!(alpha(&specialized, 64, 118), alpha(&expected, 64, 118));
    let error: u32 = specialized
        .as_chunks::<4>()
        .0
        .iter()
        .zip(expected.as_chunks::<4>().0.iter())
        .map(|(a, b)| u32::from(a[3].abs_diff(b[3])))
        .sum();
    assert!(error < 2_000, "total shadow alpha error {error}");
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn continuous_clip_keeps_its_corner_when_a_rectangle_crops_it() {
    use kurbo::{Affine, Rect};
    use peniko::{Color, Fill};
    use plico_renderer::{Scene, style::CornerRadii};

    let mut renderer = pollster::block_on(super::Renderer::new()).unwrap();
    let size = [144, 128];
    let background = [0.; 4];
    let render_scene = |crop_left| {
        let mut scene = Scene::new();
        scene.push_box_clip(
            Affine::IDENTITY,
            Rect::new(8., 8., 128., 112.),
            CornerRadii::uniform(16.),
            1.,
        );
        scene.push_clip_layer(Affine::IDENTITY, &Rect::new(crop_left, 0., 144., 128.));
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0., 0., 144., 128.),
        );
        scene.pop_layer();
        scene.pop_layer();
        scene
    };

    let alpha = |pixels: &[u8], x, y| pixels[(y * size[0] as usize + x) * 4 + 3];
    for (crop_left, edge, inside_alpha) in [(44., 44, 255), (12., 12, 255), (12.25, 12, 191)] {
        renderer.trim_raster_cache();
        renderer.force_no_analytic_clip_reduction(false);
        let scene = render_scene(crop_left);
        let analytic = renderer
            .render_scene(&scene, size, background, false)
            .unwrap();
        assert!(renderer.batch_stats().analytic_clip_draws > 0);
        assert_eq!(renderer.raster_cache_stats()[0].1, 0);
        assert_eq!(alpha(&analytic, edge - 1, 60), 0);
        assert_eq!(alpha(&analytic, edge, 60), inside_alpha);
        assert_eq!(alpha(&analytic, 127, 8), 0);

        renderer.force_no_analytic_clip_reduction(true);
        let raster = renderer
            .render_scene(&scene, size, background, false)
            .unwrap();
        let total_error: u32 = analytic
            .as_chunks::<4>()
            .0
            .iter()
            .zip(raster.as_chunks::<4>().0.iter())
            .map(|(a, b)| u32::from(a[3].abs_diff(b[3])))
            .sum();
        assert!(
            total_error < 2_000,
            "crop {crop_left}: total alpha error {total_error}"
        );
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn direct_viewport_restores_static_strips_and_clears_old_content() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let size = [129, 97];
    let bg = [0.3, 0.55, 0.7, 0.5];
    let edge = Quad::new([0., 0., 129., 97.], [0.4, 0.1, 0.2, 0.4]);
    let stale = Quad::new([18., 20., 85., 54.], [1.; 4]);
    let fresh = Quad::new([32., 20., 45., 30.], [0.2, 0.8, 0.1, 0.7]);
    let updated = [crate::Draw::Quad(&edge), crate::Draw::Quad(&fresh)];
    let expected = renderer.render_items(&updated, size, bg, 0.).unwrap();
    // Recycle the oracle's texture as a drawable with deliberately wrong
    // initial pixels. Keep the retained target separate across presents.
    renderer.render(&[], size, [1., 0., 1., 1.], 0.).unwrap();
    let mut surface = renderer.target.take().unwrap();
    let retained = renderer.render(&[edge, stale], size, bg, 0.).unwrap();
    for dirty in [[12, 9, 100, 80], [0, 0, 129, 80], [0, 15, 129, 82]] {
        let encoder = renderer
            .encode_prepared_regions(
                DrawSource::Borrowed(&updated),
                size,
                bg,
                0.,
                Some(&[dirty]),
                Some(Drawable {
                    view: &surface.view,
                    preserved: false,
                }),
            )
            .unwrap();
        assert_eq!(renderer.batch_stats.passes, 1);
        std::mem::swap(&mut surface, renderer.target.as_mut().unwrap());
        let actual = renderer.read_frame(encoder, size).unwrap();
        std::mem::swap(&mut surface, renderer.target.as_mut().unwrap());
        assert!(actual == expected, "viewport {dirty:?}");
        assert!(renderer.read_retained_rgba().unwrap().unwrap().1 == retained);
    }
}
