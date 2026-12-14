use super::Renderer;
use crate::image::{ImageSampling, premultiplied_rgba};
use peniko::{Extend, ImageData, ImageQuality};
use std::sync::Arc;

fn source() -> ImageData {
    premultiplied_rgba([1, 1], vec![255; 4])
}

fn upload(renderer: &mut Renderer, image: &ImageData) {
    renderer
        .images
        .get(
            &renderer.device,
            &renderer.queue,
            &renderer.atlas_texture.layout,
            image,
            &ImageSampling {
                quality: ImageQuality::Low,
                extend: [Extend::Pad; 2],
                mipmaps: false,
                sample_mips: false,
            }
            .binding_key(image),
        )
        .unwrap();
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn warm_image_cache_hits_do_not_upload_again() {
    const FRAMES: usize = 4;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let sources: Vec<_> = (0..256).map(|_| source()).collect();
    for image in &sources {
        upload(&mut renderer, image);
    }
    let (_, _, initial_uploads, _) = renderer.image_cache_stats();
    for frame in 0..FRAMES {
        renderer.images.begin_frame(None);
        // Vary the access order while visiting every entry once per frame.
        for index in 0..sources.len() {
            let index = (index * 97 + frame) % sources.len();
            upload(&mut renderer, &sources[index]);
        }
        renderer.images.finish_frame();
    }
    let (entries, _, uploads, hits) = renderer.image_cache_stats();
    assert_eq!(entries, sources.len());
    assert_eq!(uploads, initial_uploads);
    assert_eq!(hits, (FRAMES * sources.len()) as u64);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn retained_images_survive_without_draws_and_retired_images_are_reclaimed() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let retained = source();
    let retired = source();
    let idle = source();
    let transient = source();
    renderer.images.begin_frame(None);
    for image in [&retained, &retired, &idle] {
        renderer.images.retain_source(image.data.id());
        upload(&mut renderer, image);
    }
    upload(&mut renderer, &transient);
    drop(transient);
    renderer.images.finish_frame();
    assert_eq!(renderer.image_cache_stats().0, 3);

    drop(retired);
    for frame in 1..=241 {
        renderer.images.begin_frame(None);
        renderer.images.retain_source(retained.data.id());
        renderer.images.finish_frame();
        assert_eq!(
            renderer.image_cache_stats().0,
            if frame <= 240 { 2 } else { 1 }
        );
    }
    // Only the registered source was kept, even though both still have CPU owners.
    let uploads = renderer.image_cache_stats().2;
    upload(&mut renderer, &retained);
    assert_eq!(renderer.image_cache_stats().2, uploads);
    upload(&mut renderer, &idle);
    assert_eq!(renderer.image_cache_stats().2, uploads + 1);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn retained_source_stamps_do_not_hide_a_reusable_allocation() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let retained = source();
    let released = source();
    renderer.images.begin_frame(None);
    upload(&mut renderer, &retained);
    upload(&mut renderer, &released);
    renderer.images.finish_frame();

    renderer.images.begin_frame(None);
    renderer.images.retain_source(retained.data.id());
    renderer.images.finish_frame();
    drop(released);
    // The oldest entry was stamped by retention without being promoted.
    // A more recent texture has been released and is still a valid donor.
    let bindings = renderer.image_binding_stats().1;
    upload(&mut renderer, &source());
    assert_eq!(renderer.image_binding_stats().1, bindings);
    assert_eq!(renderer.image_cache_stats().0, 2);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn one_large_upload_can_evict_multiple_older_textures() {
    const MIB: usize = 1024 * 1024;
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let pixels = Arc::new(vec![255; 24 * MIB]);
    let prior: Vec<_> = (0..4)
        .map(|_| ImageData {
            data: peniko::Blob::new(pixels.clone()),
            width: 4096,
            height: 1536,
            ..source()
        })
        .collect();
    renderer.images.begin_frame(None);
    for image in &prior {
        upload(&mut renderer, image);
    }
    let incoming = premultiplied_rgba([4096, 4096], vec![255; 64 * MIB]);
    upload(&mut renderer, &incoming);
    let (count, bytes, uploads, _) = renderer.image_cache_stats();
    assert_eq!((count, bytes, uploads), (3, 112 * MIB, 5));
    for image in &prior[2..] {
        upload(&mut renderer, image);
    }
    assert_eq!(renderer.image_cache_stats().2, uploads);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn pressure_reuses_compatible_textures_with_live_cpu_snapshots() {
    use kurbo::Affine;
    use plico_renderer::Scene;

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let images: Vec<_> = (0..=256)
        .map(|index| premultiplied_rgba([1, 1], vec![index as u8, (index >> 8) as u8, 123, 255]))
        .collect();
    let render = |renderer: &mut Renderer, image: &ImageData| {
        let mut scene = Scene::new();
        scene.draw_image(image.into(), Affine::IDENTITY);
        renderer
            .render_scene(&scene, [1, 1], [0.; 4], false)
            .unwrap()
    };
    let mut warmup = Scene::new();
    for (index, image) in images[..256].iter().enumerate() {
        warmup.draw_image(
            image.into(),
            Affine::translate(((index % 16) as f64, (index / 16) as f64)),
        );
    }
    let pixels = renderer
        .render_scene(&warmup, [16, 16], [0.; 4], false)
        .unwrap();
    assert!(
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(&images[..256])
            .all(|(pixel, image)| pixel == image.data.data())
    );
    let bindings = renderer.image_binding_stats().1;
    assert_eq!(renderer.image_cache_stats().0, 256);
    assert_eq!(render(&mut renderer, &images[256]), images[256].data.data());
    assert_eq!(renderer.image_binding_stats().1, bindings);
    assert_eq!(renderer.image_cache_stats().0, 256);
    assert_eq!(renderer.image_cache_stats().2, 257);

    // Replaying the evicted source must reupload the original CPU snapshot.
    assert_eq!(render(&mut renderer, &images[0]), images[0].data.data());
    assert_eq!(renderer.image_cache_stats().2, 258);

    // The next eviction candidate is still referenced by this draw stream.
    let new = premultiplied_rgba([1, 1], vec![0, 64, 255, 255]);
    let mut scene = Scene::new();
    scene.draw_image((&new).into(), Affine::IDENTITY);
    scene.draw_image((&images[2]).into(), Affine::translate((1., 0.)));
    let pixels = renderer
        .render_scene(&scene, [2, 1], [0.; 4], false)
        .unwrap();
    assert_eq!(&pixels[..4], new.data.data());
    assert_eq!(&pixels[4..], images[2].data.data());
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn prepared_image_sources_follow_the_current_frame_after_switches_and_trim() {
    use super::DrawSource;
    use kurbo::Affine;
    use peniko::ImageBrush;
    use plico_renderer::Scene;

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let [first, second] = [source(), source()].map(ImageBrush::new);
    let [a, b] = [&first, &second].map(|image| {
        let mut scene = Scene::new();
        for i in 0..128 {
            scene.draw_image(image.into(), Affine::translate((f64::from(i), 0.)));
        }
        renderer.prepare_scene(&scene, [128, 1]).unwrap()
    });
    assert!(a.image_source_snapshot().is_some());
    assert_ne!(a.image_source_snapshot(), b.image_source_snapshot());
    let first_id = first.image.data.id();
    let second_id = second.image.data.id();
    for (frame, has_first, has_second) in [
        (DrawSource::Prepared(&a), true, false),
        (DrawSource::Prepared(&a), true, false),
        (DrawSource::Prepared(&b), false, true),
        (DrawSource::Borrowed(&[]), false, false),
        (DrawSource::Prepared(&b), false, true),
    ] {
        renderer.begin_image_frame(frame);
        assert_eq!(renderer.images.retains_source(first_id), has_first);
        assert_eq!(renderer.images.retains_source(second_id), has_second);
        renderer.images.finish_frame();
    }
    renderer.trim_image_cache();
    renderer.begin_image_frame(DrawSource::Prepared(&b));
    assert!(renderer.images.retains_source(second_id));
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn unchanged_mask_liveness_keeps_all_cached_masks() {
    use rustc_hash::FxHashSet;

    let renderer = pollster::block_on(Renderer::new()).unwrap();
    for count in [256, 4096] {
        let mut atlas =
            crate::path_atlas::MaskAtlas::new(&renderer.device, &renderer.atlas_texture.layout);
        let masks: Vec<_> = (0..count).map(|_| source()).collect();
        let live: FxHashSet<_> = masks.iter().map(|mask| mask.data.id()).collect();
        for mask in &masks {
            assert!(!atlas.place(mask, false).unwrap().1);
        }
        atlas.upload(&renderer.queue);
        atlas.unsubmitted = false;
        atlas.begin_frame(false, |id| live.contains(&id));
        atlas.begin_frame(true, |id| live.contains(&id));
        for mask in &masks {
            assert!(atlas.place(mask, false).unwrap().1);
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn transient_masks_recheck_liveness_when_sources_or_tiles_change() {
    let renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut atlas =
        crate::path_atlas::MaskAtlas::new(&renderer.device, &renderer.atlas_texture.layout);
    let [kept, removed, added] = [source(), source(), source()];
    let kept_id = kept.data.id();
    assert!(!atlas.place(&kept, false).unwrap().1);
    assert!(!atlas.place(&removed, false).unwrap().1);
    atlas.upload(&renderer.queue);
    atlas.unsubmitted = false;
    atlas.begin_frame(false, |_| true);
    atlas.begin_frame(true, |_| panic!("retained masks were already checked"));

    atlas.begin_frame(false, |id| id == kept_id);
    assert!(atlas.place(&kept, false).unwrap().1);
    let (replacement, hit) = atlas.place(&added, false).unwrap();
    assert!(!hit);
    atlas.upload(&renderer.queue);
    atlas.unsubmitted = false;
    atlas.begin_frame(true, |id| id == kept_id);
    assert!(atlas.place(&kept, false).unwrap().1);
    assert_eq!(atlas.place(&added, false).unwrap(), (replacement, false));
}
