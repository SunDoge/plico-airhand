use super::{DrawSource, MAX_TILES, Renderer, card_cover, card_scene};

#[test]
#[ignore = "requires a working wgpu adapter"]
fn committed_layer_atlas_reuses_its_placements() {
    use kurbo::{Affine, Rect};
    use plico_renderer::Scene;

    for count in [8, 32, MAX_TILES] {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut scene = Scene::new();
        for index in 0..count {
            let x = (index % 8) as f64 * 24.;
            let y = (index / 8) as f64 * 24.;
            let clip = Rect::new(x, y, x + 20., y + 20.);
            scene.push_layer(
                peniko::BlendMode::default(),
                0.5,
                Affine::IDENTITY,
                &clip,
                None,
            );
            scene.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                peniko::Color::WHITE,
                None,
                &clip,
            );
            scene.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                peniko::Color::BLACK,
                None,
                &Rect::new(x + 2., y + 2., x + 18., y + 18.),
            );
            scene.pop_layer();
        }
        renderer
            .render_scene(&scene, [192; 2], [0.; 4], false)
            .unwrap();
        let prepared = renderer.prepare_scene(&scene, [192; 2]).unwrap();
        let source = DrawSource::Prepared(&prepared);
        let mut encoder = renderer.device.create_command_encoder(&Default::default());
        for _ in 0..2 {
            let slots = renderer
                .encode_atlas_layers(source, [192; 2], &mut encoder, false)
                .unwrap();
            assert!(slots.packed_slot.is_some());
            assert_eq!(
                renderer.layer_atlas.as_ref().unwrap().placements.len(),
                count
            );
            let parent = renderer
                .encode_items(source, [192; 2], [0.; 2], &mut encoder, false, false)
                .unwrap();
            assert_eq!(parent.instances.len(), count);
            renderer.pass_scratch.instances = parent.instances;
            renderer.pass_scratch.scissors = parent.scissors;
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn atlas_reuses_a_single_visible_tile_after_initial_packing() {
    let first = card_cover([12, 45, 80, 255]);
    let packed = card_cover([105, 31, 59, 255]);
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    for (count, cover, has_atlas, passes) in [
        (1, &first, false, 1),
        (2, &packed, true, 1),
        (1, &packed, true, 0),
    ] {
        let scene = card_scene(count, cover, None);
        let actual = renderer
            .render_scene(&scene, [48, 24], [0.; 4], false)
            .unwrap();
        let expected = separate
            .render_scene(&scene, [48, 24], [0.; 4], false)
            .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(renderer.layer_atlas.is_some(), has_atlas);
        assert_eq!(renderer.batch_stats().layer_color_passes, passes);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn atlas_parent_bindings_survive_an_intervening_nested_layer() {
    use kurbo::{Affine, Rect};
    use peniko::BlendMode;
    use plico_renderer::Scene;

    let red = card_cover([210, 50, 40, 255]);
    let blue = card_cover([30, 48, 210, 255]);
    let green = card_cover([42, 200, 57, 255]);
    let size = [96, 24];
    let mut scene = Scene::new();
    scene.draw_image((&blue).into(), Affine::scale(0.25));
    scene.append_scene(card_scene(1, &red, None), Affine::translate((16., 0.)));
    scene.push_layer(
        BlendMode::default(),
        0.5,
        Affine::IDENTITY,
        &Rect::new(40., 0., 60., 20.),
        None,
    );
    scene.append_scene(card_scene(1, &blue, None), Affine::translate((40., 0.)));
    scene.pop_layer();
    scene.append_scene(card_scene(1, &green, None), Affine::translate((64., 0.)));
    scene.draw_image(
        (&red).into(),
        Affine::translate((84., 0.)) * Affine::scale(0.125),
    );
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    for _ in 0..2 {
        let actual = renderer.render_scene(&scene, size, [0.; 4], false).unwrap();
        let expected = separate.render_scene(&scene, size, [0.; 4], false).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(renderer.layer_atlas.as_ref().unwrap().committed.len(), 2);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn wide_layer_grows_the_atlas_without_repainting_narrow_neighbors() {
    use kurbo::{Affine, Rect};
    use peniko::{BlendMode, Color, Fill};
    use plico_renderer::Scene;

    let cover = card_cover([177, 20, 60, 255]);
    let narrow = card_scene(2, &cover, None);
    let mut wide = Scene::new();
    wide.append_scene(narrow.clone(), Affine::IDENTITY);
    let clip = Rect::new(0., 24., 1104., 54.);
    wide.push_layer(BlendMode::default(), 0.75, Affine::IDENTITY, &clip, None);
    wide.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::WHITE,
        None,
        &clip.to_rounded_rect(4.),
    );
    wide.draw_image(
        (&cover).into(),
        Affine::translate((1076., 29.)) * Affine::scale(0.25),
    );
    wide.pop_layer();

    let size = [1120, 64];
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    for (scene, widest, passes) in [(&narrow, 64, 1), (&wide, 2048, 1), (&wide, 2048, 0)] {
        let actual = renderer.render_scene(scene, size, [0.; 4], false).unwrap();
        let expected = separate.render_scene(scene, size, [0.; 4], false).unwrap();
        assert_eq!(actual, expected);
        let atlas = renderer.layer_atlas.as_ref().unwrap();
        assert_eq!(atlas.target.as_ref().unwrap().size[0], widest);
        assert_eq!(renderer.batch_stats().layer_color_passes, passes);
        if widest == 2048 && passes == 1 {
            assert!(renderer.batch_stats().layer_atlas_copied_pixels > 0);
            let [_, _, width, height] = atlas
                .committed
                .iter()
                .max_by_key(|tile| tile.rect[2])
                .unwrap()
                .rect;
            assert_eq!(
                renderer.batch_stats().layer_atlas_cleared_pixels,
                u64::from(width) * u64::from(height)
            );
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn layer_atlas_reuses_returning_sampling_phases_in_existing_space() {
    use kurbo::Affine;
    use plico_renderer::Scene;

    let cover = card_cover([100, 30, 68, 230]);
    let seed = card_scene(3, &cover, None);
    let cards = card_scene(2, &cover, None);
    let size = [112, 48];
    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    let move_cards = |cards: &Scene, y| {
        let mut scene = Scene::new();
        scene.append_cached_scene(cards.clone(), Affine::translate((0., y)));
        scene
    };

    atlas
        .render_scene(&move_cards(&seed, 8.), size, [0.; 4], false)
        .unwrap();
    let initial_size = atlas
        .layer_atlas
        .as_ref()
        .unwrap()
        .target
        .as_ref()
        .unwrap()
        .size;
    for (y, passes) in [(8.5, 1), (9., 0), (9.5, 0), (10., 0)] {
        let scene = move_cards(&cards, y);
        let actual = atlas.render_scene(&scene, size, [0.; 4], false).unwrap();
        let expected = separate.render_scene(&scene, size, [0.; 4], false).unwrap();
        assert!(actual == expected, "offset {y}");
        assert_eq!(atlas.batch_stats().layer_color_passes, passes, "offset {y}");
        let cached = atlas.layer_atlas.as_ref().unwrap();
        assert_eq!(cached.target.as_ref().unwrap().size, initial_size);
    }
}
