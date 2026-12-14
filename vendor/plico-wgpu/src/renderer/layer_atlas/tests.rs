use super::*;

mod coverage;
mod positioned_glyphs;
mod preparation;

#[test]
fn ordered_atlas_placement_finds_the_first_available_pixel() {
    for seed in 0..32_u32 {
        let [width, height] = [29, 23];
        let mut placed = Vec::<[u32; 4]>::new();
        for index in 0..MAX_TILES as u32 {
            let w = 1 + (seed + index * 11) % 12;
            let h = 1 + (seed * 3 + index * 7) % 11;
            let expected = (0..=height - h)
                .flat_map(|y| (0..=width - w).map(move |x| [x, y]))
                .find(|&[x, y]| {
                    placed.iter().all(|&[left, top, tw, th]| {
                        x >= left + tw || x + w <= left || y >= top + th || y + h <= top
                    })
                });
            let actual = vacant_origin([w, h], [width, height], placed.iter().copied());
            assert_eq!(actual, expected, "seed {seed}, tile {index}");
            if let Some([x, y]) = actual
                && (seed + index) % 5 != 0
            {
                let insertion = placed.partition_point(|rect| rect[0] < x);
                placed.insert(insertion, [x, y, w, h]);
            }
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn prepared_layer_index_matches_linear_traversal() {
    use kurbo::{Affine, Rect};
    use plico_renderer::Scene;

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut scene = Scene::new();
    let fill = |scene: &mut Scene, rect: &Rect| {
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            peniko::Color::WHITE,
            None,
            rect,
        );
    };
    for row in 0..4 {
        for i in 0..1024 {
            let x = f64::from(i % 32);
            let y = f64::from(row * 40 + i / 32);
            fill(&mut scene, &Rect::new(x, y, x + 1., y + 1.));
        }
        let clip = Rect::new(40., f64::from(row * 40), 60., f64::from(row * 40 + 32));
        scene.push_layer(
            peniko::BlendMode::default(),
            0.5,
            Affine::IDENTITY,
            &clip,
            None,
        );
        fill(&mut scene, &clip);
        fill(&mut scene, &clip.inset(-2.));
        scene.pop_layer();
    }
    let prepared = renderer.prepare_scene(&scene, [128, 192]).unwrap();
    let source = DrawSource::Prepared(&prepared);
    let indexed: Vec<_> = source.layers().map(|(index, _)| index).collect();
    let linear: Vec<_> = source
        .iter()
        .enumerate()
        .filter_map(|(index, draw)| matches!(draw, crate::Draw::Layer(_)).then_some(index))
        .collect();
    assert_eq!(indexed.len(), 4);
    assert_eq!(indexed, linear);
}

fn card_cover(color: [u8; 4]) -> peniko::ImageBrush {
    use peniko::{Blob, ImageAlphaType, ImageBrush, ImageData, ImageFormat};

    ImageBrush::new(ImageData {
        data: Blob::new(std::sync::Arc::new(color.repeat(64 * 64))),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width: 64,
        height: 64,
    })
}

fn card_scene(
    count: usize,
    cover: &peniko::ImageBrush,
    second: Option<&peniko::ImageBrush>,
) -> plico_renderer::Scene {
    use kurbo::{Affine, Rect, Stroke};
    use peniko::{BlendMode, Color, Fill};

    let mut cards = plico_renderer::Scene::new();
    for i in 0..count {
        let x = (i % 8) as f64 * 24.;
        let y = (i / 8) as f64 * 24.;
        let clip = Rect::new(x, y, x + 20., y + 20.);
        cards.push_layer(BlendMode::default(), 0.65, Affine::IDENTITY, &clip, None);
        cards.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &clip.to_rounded_rect(4.),
        );
        cards.draw_image(
            cover.into(),
            Affine::translate((x + 3., y + 3.)) * Affine::scale(0.2),
        );
        if let Some(second) = second.filter(|_| i % 2 == 0) {
            cards.draw_image(
                second.into(),
                Affine::translate((x + 7., y + 5.)) * Affine::scale(0.15),
            );
        }
        cards.stroke(
            &Stroke::new(2.),
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &clip.inset(-2.).to_rounded_rect(3.),
        );
        cards.pop_layer();
    }
    cards
}

#[cfg(all(target_os = "linux", feature = "system-text"))]
fn titled_cards(count: u32, changed: bool) -> plico_renderer::Scene {
    use kurbo::{Affine, Rect};
    use peniko::{BlendMode, Color, Fill};
    use plico_renderer::{PaintCommand, Scene, paragraph::ParagraphRequest, style::Paint};
    use std::sync::Arc;

    let mut cards = Scene::new();
    for i in 0..count {
        let x = 8. + f64::from(i % 4) * 84.;
        let y = f64::from(i / 4) * 40.;
        let clip = Rect::new(x, y + 5., x + 76., y + 35.);
        cards.push_layer(BlendMode::default(), 0.75, Affine::IDENTITY, &clip, None);
        cards.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &clip.to_rounded_rect(4.),
        );
        let request = ParagraphRequest::from_paint(
            &Paint {
                text: Some(if changed && i == 0 {
                    "Renamed".into()
                } else {
                    format!("Card {i}").into()
                }),
                font_size: 13.,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        cards.commands.push(PaintCommand::Paragraph {
            request: Arc::new(request),
            transform: Affine::translate((x + 6.125, y + 11.)),
        });
        cards.pop_layer();
    }
    cards
}

#[test]
#[ignore = "requires a working wgpu adapter"]
#[cfg(all(target_os = "linux", feature = "system-text"))]
fn titled_atlas_cards_keep_rasters_for_integer_motion() {
    use kurbo::Affine;
    use plico_renderer::Scene;

    let cards = titled_cards(4, false);
    let changed = titled_cards(4, true);
    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    separate.force_layer_repaint = true;
    for (cards, (x, y), passes) in [
        (&cards, (0., 0.), 1),
        (&cards, (0., 1.), 0),
        (&cards, (0.25, 1.), 1),
        (&cards, (0.25, 2.), 0),
        (&changed, (0.25, 2.), 1),
        (&changed, (0.25, 3.), 0),
    ] {
        let mut scene = Scene::new();
        scene.append_cached_scene(cards.clone(), Affine::translate((x, y)));
        atlas.trim_native_atlas();
        let actual = atlas
            .render_scene(&scene, [352, 48], [0.; 4], false)
            .unwrap();
        let expected = separate
            .render_scene(&scene, [352, 48], [0.; 4], false)
            .unwrap();
        let max = actual
            .iter()
            .zip(&expected)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap();
        assert_eq!(max, 0, "offset {x},{y}");
        assert_eq!(
            atlas.batch_stats().layer_color_passes,
            passes,
            "offset {x},{y}"
        );
        assert_eq!(atlas.text_stats().cached_glyphs == 0, passes == 0);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
#[cfg(all(target_os = "linux", feature = "system-text"))]
fn retained_atlas_titles_leave_glyphs_for_a_layer_beyond_tile_limit() {
    let size = [352, 680];
    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    atlas
        .render_scene(&titled_cards(MAX_TILES as u32, false), size, [0.; 4], false)
        .unwrap();
    assert_eq!(
        atlas.batch_stats().layer_atlas_content_draws,
        MAX_TILES as u64
    );

    atlas.trim_native_atlas();
    let overflow = titled_cards(MAX_TILES as u32 + 1, false);
    let actual = atlas.render_scene(&overflow, size, [0.; 4], false).unwrap();
    assert_eq!(atlas.batch_stats().layer_atlas_content_draws, 0);
    assert_eq!(atlas.batch_stats().layer_color_passes, 1);
    assert!(atlas.text_stats().cached_glyphs > 0);

    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    reference.force_separate_layers = true;
    let expected = reference
        .render_scene(&overflow, size, [0.; 4], false)
        .unwrap();
    assert!(actual == expected);
}

#[test]
#[ignore = "requires a working wgpu adapter"]
#[cfg(all(target_os = "linux", feature = "system-text"))]
fn retained_title_rasters_survive_glyph_atlas_eviction() {
    use kurbo::Affine;
    use plico_renderer::Scene;

    let cards = titled_cards(4, false);
    let changed = titled_cards(4, true);
    let mut cached = pollster::block_on(Renderer::new()).unwrap();
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    cached.force_separate_layers = true;
    reference.force_separate_layers = true;
    reference.force_layer_repaint = true;
    for (cards, y, passes) in [(&cards, 0., 4), (&cards, 1., 0), (&changed, 2., 1)] {
        cached.trim_native_atlas();
        let mut scene = Scene::new();
        scene.append_cached_scene(cards.clone(), Affine::translate((0., y)));
        let actual = cached
            .render_scene(&scene, [352, 48], [0.; 4], false)
            .unwrap();
        let expected = reference
            .render_scene(&scene, [352, 48], [0.; 4], false)
            .unwrap();
        assert!(actual == expected, "offset {y}");
        assert_eq!(cached.batch_stats().layer_color_passes, passes);
        assert_eq!(cached.text_stats().cached_glyphs == 0, passes == 0);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn atlas_reuses_integer_scroll_without_reusing_a_different_sampling_phase() {
    use kurbo::Affine;
    use plico_renderer::Scene;

    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    let cover = card_cover([101, 53, 113, 211]);
    let alternate = card_cover([41, 112, 199, 230]);
    let cards = card_scene(8, &cover, Some(&alternate));
    for (y, passes) in [(0., 1), (1., 0), (1.25, 1), (2., 1), (3., 0)] {
        let mut scene = Scene::new();
        scene.append_cached_scene(cards.clone(), Affine::translate((0., y)));
        let actual = atlas
            .render_scene(&scene, [192, 64], [0.; 4], false)
            .unwrap();
        let expected = separate
            .render_scene(&scene, [192, 64], [0.; 4], false)
            .unwrap();
        assert!(actual == expected, "frame at offset {y}");
        assert_eq!(
            atlas.batch_stats().layer_color_passes,
            passes,
            "frame at offset {y}"
        );
    }
}

#[cfg(all(target_os = "linux", feature = "system-text"))]
fn sparse_damage_title_frames(marker_x: f64) -> [plico_renderer::Scene; 2] {
    use kurbo::{Affine, Rect};
    use peniko::{Color, Fill};
    use plico_renderer::Scene;

    let cards = titled_cards(96, false);
    [Color::from_rgb8(12, 34, 56), Color::WHITE].map(|color| {
        let mut scene = Scene::new();
        scene.append_cached_scene(cards.clone(), Affine::IDENTITY);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            color,
            None,
            &Rect::new(marker_x, 16., marker_x + 3., 19.),
        );
        scene
    })
}

#[test]
#[ignore = "requires a working wgpu adapter"]
#[cfg(all(target_os = "linux", feature = "system-text"))]
fn sparse_damage_only_reserves_layers_sampled_by_the_frame() {
    let size = [400, 960];
    for (marker_x, reserved) in [(16., 1), (380., 0)] {
        let [before, after] = sparse_damage_title_frames(marker_x);
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        renderer.force_separate_layers = true;
        renderer.render_scene(&before, size, [0.; 4], true).unwrap();
        assert_eq!(renderer.batch_stats().layer_color_passes, 96);
        let actual = renderer.render_scene(&after, size, [0.; 4], true).unwrap();
        assert_eq!(renderer.batch_stats().layer_color_passes, 0);
        assert_eq!(
            renderer.layer_used.iter().filter(|used| **used).count(),
            reserved
        );
        assert_eq!(renderer.layer_pool_stats().entries, 96);

        let expected = renderer.render_scene(&after, size, [0.; 4], false).unwrap();
        assert!(actual == expected);
        assert_eq!(renderer.batch_stats().layer_color_passes, 0);
        assert_eq!(renderer.layer_used.iter().filter(|used| **used).count(), 96);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
#[cfg(all(target_os = "linux", feature = "system-text"))]
fn image_source_walk_skips_text_only_layers() {
    use kurbo::Affine;

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut cards = titled_cards(96, false);
    let cover = card_cover([32, 85, 151, 255]);
    for count in 0..=1 {
        if count == 1 {
            cards.append_cached_scene(card_scene(1, &cover, None), Affine::translate((360., 8.)));
        }
        let prepared = renderer.prepare_scene(&cards, [400, 960]).unwrap();
        assert_eq!(
            super::DrawSource::Prepared(&prepared).layers().count(),
            96 + count
        );
        let mut visited = Vec::new();
        prepared.visit_image_sources(&mut |id| visited.push(id));
        assert_eq!(visited, vec![cover.image.data.id(); count]);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn disjoint_partial_damage_keeps_untouched_atlas_tiles_available() {
    use kurbo::{Affine, Rect};
    use peniko::{BlendMode, Color, Fill};
    use plico_renderer::Scene;

    for edited in [0, 7] {
        let mut atlas = pollster::block_on(Renderer::new()).unwrap();
        let mut separate = pollster::block_on(Renderer::new()).unwrap();
        separate.force_separate_layers = true;
        let size = [400, 96];
        for (frame, passes) in [1, 1, 0].into_iter().enumerate() {
            let mut scene = Scene::new();
            for index in 0..8 {
                let x = 8. + index as f64 * 48.;
                let clip = Rect::new(x, 16., x + 28., 44.);
                scene.push_layer(BlendMode::default(), 0.6, Affine::IDENTITY, &clip, None);
                let color = if frame > 0 && index == edited {
                    Color::BLACK
                } else {
                    Color::WHITE
                };
                for (rect, color) in [
                    (clip, color),
                    (clip.inset(-4.), Color::from_rgb8(92, 34, 151)),
                ] {
                    scene.fill(Fill::NonZero, Affine::IDENTITY, color, None, &rect);
                }
                scene.pop_layer();
            }
            if frame == 2 {
                let overlay_x = 16. + (7 - edited) as f64 * 48.;
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgba8(23, 94, 192, 128),
                    None,
                    &Rect::new(overlay_x, 22., overlay_x + 4., 26.),
                );
            }
            let actual = atlas
                .render_scene(&scene, size, [0.; 4], frame > 0)
                .unwrap();
            let expected = separate.render_scene(&scene, size, [0.; 4], false).unwrap();
            assert!(actual == expected);
            if frame > 0 {
                assert!(atlas.scene_damage_coverage(size) < 0.1);
            }
            assert_eq!(
                atlas.batch_stats().layer_color_passes,
                passes,
                "frame {frame}"
            );
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn layered_cards_keep_order_across_texture_runs_and_partial_repaint() {
    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    let cover = card_cover([101, 53, 113, 211]);
    let first = card_cover([190, 32, 66, 205]);
    let second = card_cover([41, 112, 199, 230]);
    for (alternate, draws, clears) in [(&first, 12, 0), (&second, 8, 1)] {
        let cards = card_scene(8, &cover, Some(alternate));
        let actual = atlas
            .render_scene(&cards, [192, 32], [0.; 4], false)
            .unwrap();
        let expected = separate
            .render_scene(&cards, [192, 32], [0.; 4], false)
            .unwrap();
        assert!(
            actual == expected,
            "layered cards differ from dedicated color passes"
        );
        let stats = atlas.batch_stats();
        assert_eq!(stats.layer_color_passes, 1);
        assert_eq!(stats.layer_atlas_content_draws, draws);
        assert_eq!(stats.clear_draw_calls, clears);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn atlas_uploads_respect_pass_boundaries_and_retained_tiles() {
    use kurbo::{Affine, Rect};
    use plico_renderer::Scene;

    for count in [8, MAX_TILES] {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut reference = pollster::block_on(Renderer::new()).unwrap();
        reference.force_separate_layers = true;
        renderer.force_layer_repaint = true;
        let build = |different, mixed_geometry, gradients| {
            let mut scene = Scene::new();
            for i in 0..count {
                let x = (i % 8) as f64 * 24.;
                let y = (i / 8) as f64 * 24.;
                let clip = Rect::new(x, y, x + 20., y + 20.);
                scene.push_layer(
                    peniko::BlendMode::default(),
                    0.5,
                    Affine::IDENTITY,
                    &clip,
                    None,
                );
                let color = if different && i % 2 == 0 {
                    peniko::Color::from_rgb8(88, 42, 31)
                } else {
                    peniko::Color::BLACK
                };
                if gradients && i % 2 == 1 {
                    let gradient = peniko::Gradient::new_linear((x, y), (x + 20., y + 20.))
                        .with_stops([
                            peniko::Color::WHITE,
                            peniko::Color::from_rgba8(90, 41, 200, 140),
                        ]);
                    for rect in [clip, clip.inset(-3.)] {
                        scene.fill(
                            peniko::Fill::NonZero,
                            Affine::IDENTITY,
                            &gradient,
                            None,
                            &rect,
                        );
                    }
                    scene.pop_layer();
                    continue;
                }
                scene.fill(
                    peniko::Fill::NonZero,
                    Affine::IDENTITY,
                    peniko::Color::WHITE,
                    None,
                    &clip,
                );
                let inner = clip.inset(-3.);
                if mixed_geometry && i % 2 == 1 {
                    scene.fill(
                        peniko::Fill::NonZero,
                        Affine::IDENTITY,
                        color,
                        None,
                        &inner.to_rounded_rect(3.),
                    );
                } else {
                    scene.fill(peniko::Fill::NonZero, Affine::IDENTITY, color, None, &inner);
                }
                scene.pop_layer();
            }
            scene
        };
        let scene = build(false, false, false);
        let recolored = build(true, false, false);
        let mixed = build(false, true, false);
        let gradients = build(false, false, true);
        let cover = card_cover([101, 53, 113, 211]);
        let cards = card_scene(count, &cover, None);
        let size = [192; 2];
        let mut shifted = Scene::new();
        shifted.append_cached_scene(scene.clone(), Affine::translate((1., 1.)));
        for (label, first, second) in [
            ("static", &scene, &scene),
            ("moving", &scene, &shifted),
            ("partial", &scene, &recolored),
            ("mixed", &mixed, &mixed),
            ("gradient", &gradients, &gradients),
            ("cards", &cards, &cards),
        ] {
            renderer.force_layer_repaint = label != "partial";
            for i in 0..4 {
                let frame = if i % 2 == 1 { second } else { first };
                let plan = renderer
                    .plan_scene_frame(frame, size, [0.; 4], false)
                    .unwrap();
                let encoder = renderer.encode_scene_plan(plan).unwrap();
                let pixels = renderer.read_frame(encoder, size).unwrap();
                if label == "partial" {
                    let expected = reference.render_scene(frame, size, [0.; 4], false).unwrap();
                    assert!(pixels == expected, "{count} tiles, {label}, frame {i}");
                }
                if i < 2 {
                    continue;
                }
                let stats = renderer.batch_stats();
                // Both recolor variants have been submitted. Alternating them
                // again should sample the retained tiles without repainting.
                if label != "cards" {
                    assert_eq!(
                        stats.layer_color_passes,
                        u64::from(label != "partial"),
                        "{count} tiles, {label}, frame {i}"
                    );
                    assert_eq!(
                        stats.layer_atlas_content_draws,
                        match label {
                            "gradient" => 2,
                            "partial" => 0,
                            _ => 1,
                        },
                    );
                }
                if !matches!(label, "partial" | "cards") {
                    assert_eq!(
                        stats.layer_atlas_uniform_writes,
                        u64::from(label == "moving" && stats.layer_atlas_content_draws > 1)
                    );
                }
                assert_eq!(
                    stats.clear_draw_calls, 0,
                    "{count} tiles, {label}, frame {i}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn atlas_batches_linear_gradients_and_borders_with_their_original_pipelines() {
    use kurbo::{Affine, Rect, Stroke};
    use peniko::{BlendMode, Color, Fill, Gradient, InterpolationAlphaSpace};
    use plico_renderer::Scene;

    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    let size = [160, 96];
    for frame in 0..3 {
        let mut scene = Scene::new();
        for index in 0..15 {
            let x = f64::from(index % 5) * 32.;
            let y = f64::from(index / 5) * 32.;
            let clip = Rect::new(x, y, x + 28., y + 28.);
            scene.push_layer(BlendMode::default(), 0.75, Affine::IDENTITY, &clip, None);
            let a = Color::from_rgba8(92, 14 + frame * 11, 210, 139);
            let b = Color::from_rgba8(211, 72, 44, 194);
            let mode = if index % 2 == 0 {
                InterpolationAlphaSpace::Premultiplied
            } else {
                InterpolationAlphaSpace::Unpremultiplied
            };
            let gradient = Gradient::new_linear((x, y + 2.), (x + 17., y + 23.))
                .with_stops([a, b])
                .with_interpolation_alpha_space(mode);
            for rect in [clip.inset(-1.), clip.inset(-3.)] {
                let rounded = rect.to_rounded_rect(4.);
                match index % 3 {
                    0 => scene.fill(Fill::NonZero, Affine::IDENTITY, a, None, &rounded),
                    1 => scene.fill(Fill::NonZero, Affine::IDENTITY, &gradient, None, &rounded),
                    _ => scene.stroke(&Stroke::new(2.), Affine::IDENTITY, b, None, &rounded),
                }
            }
            scene.pop_layer();
        }
        let actual = atlas.render_scene(&scene, size, [0.; 4], false).unwrap();
        let expected = separate.render_scene(&scene, size, [0.; 4], false).unwrap();
        let max = actual
            .iter()
            .zip(&expected)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap();
        assert_eq!(max, 0, "frame {frame}");
        let stats = atlas.batch_stats();
        assert_eq!(stats.layer_atlas_content_draws, 2);
        assert_eq!(stats.layer_color_passes, 1);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn plain_tile_batch_preserves_integer_clips_and_fractional_fallback() {
    use kurbo::{Affine, Rect, RoundedRectRadii};
    use peniko::{BlendMode, Color, Fill};
    use plico_renderer::Scene;

    let mut tiles = Scene::new();
    let count = 32;
    for index in 0..count {
        let x = f64::from(index % 8) * 32.;
        let y = f64::from(index / 8) * 32.;
        let width = f64::from(18 + index % 7);
        let height = f64::from(17 + index % 9);
        let clip = Rect::new(x + 2., y + 2., x + width + 2., y + height + 2.);
        tiles.push_layer(BlendMode::default(), 0.6, Affine::IDENTITY, &clip, None);
        if index % 2 == 0 {
            tiles.push_clip_layer(
                Affine::IDENTITY,
                &Rect::new(x + 4., y + 4., x + width - 1., y + height).to_rounded_rect(3.75),
            );
        } else {
            tiles.push_clip_layer(
                Affine::IDENTITY,
                &Rect::new(x, y + 4., x + width - 1., y + height + 3.),
            );
        }
        tiles.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(211, 69, 42, 113 + index as u8 % 16),
            None,
            &Rect::new(x, y, x + width, y + height)
                .to_rounded_rect(0.75 + f64::from(index) * 0.375),
        );
        tiles.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(53, 123, 190, 180),
            None,
            &Rect::new(x + 7., y + 8., x + width + 2., y + height - 4.)
                .to_rounded_rect(RoundedRectRadii::new(3., 1.25, 4., 0.)),
        );
        tiles.pop_layer();
        tiles.pop_layer();
    }
    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    for (offset, draws) in [(0., 1), (0.25, count as u64)] {
        let mut scene = Scene::new();
        scene.append_cached_scene(tiles.clone(), Affine::translate((offset, 0.)));
        let size = [256, 128];
        let background = [0.1, 0.3, 0.2, 1.];
        let actual = atlas.render_scene(&scene, size, background, false).unwrap();
        let expected = separate
            .render_scene(&scene, size, background, false)
            .unwrap();
        assert_eq!(actual, expected);
        assert_eq!(atlas.batch_stats().layer_atlas_content_draws, draws);
        if offset == 0. {
            assert!(atlas.batch_stats().analytic_clip_draws > 0);
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn shared_tile_pass_respects_repeated_and_changing_texture_bindings() {
    use kurbo::{Affine, Rect};
    use peniko::{Blob, Color, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat};
    use plico_renderer::Scene;
    use std::sync::Arc;

    let image = |color: [u8; 4]| {
        ImageBrush::new(ImageData {
            data: Blob::new(Arc::new(color.repeat(128 * 128))),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 128,
            height: 128,
        })
    };
    let red = image([212, 58, 22, 214]);
    let blue = image([32, 25, 219, 180]);
    let green = image([33, 201, 41, 190]);
    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    for (frame, images) in [
        [&red, &red, &blue, &blue, &red, &blue],
        [&green, &blue, &blue, &red, &red, &blue],
        [&red, &red, &blue, &blue, &red, &blue],
    ]
    .into_iter()
    .enumerate()
    {
        let moved = frame == 2;
        atlas.force_layer_repaint = moved;
        let mut scene = Scene::new();
        for (index, source) in images.into_iter().enumerate() {
            let x = index as f64 * 24. + f64::from(moved);
            let clip = Rect::new(x, 0., x + 20., 20.);
            scene.push_layer(
                peniko::BlendMode::default(),
                0.5,
                Affine::IDENTITY,
                &clip,
                None,
            );
            if matches!(index, 3 | 5) {
                for rect in [clip, clip.inset(-3.)] {
                    scene.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &rect);
                }
            } else {
                for offset in [0., 3.] {
                    let transform = Affine::translate((x + offset, offset)) * Affine::scale(0.125);
                    scene.draw_image(source.into(), transform);
                }
            }
            scene.pop_layer();
        }
        let size = [144, 24];
        let actual = atlas.render_scene(&scene, size, [0.; 4], false).unwrap();
        let expected = separate.render_scene(&scene, size, [0.; 4], false).unwrap();
        assert_eq!(actual, expected);
        let stats = atlas.batch_stats();
        assert_eq!(stats.layer_color_passes, 1);
        assert_eq!(stats.clear_draw_calls, u64::from(frame == 1));
        if frame != 1 {
            assert_eq!(stats.layer_atlas_content_draws, 5);
        }
        if moved {
            assert_eq!(stats.layer_atlas_uniform_writes, 1);
        }
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn indexed_layer_atlas_matches_separate_layers_after_reorder_and_growth() {
    use kurbo::{Affine, Rect};
    use plico_renderer::Scene;

    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    let size = [192, 320];
    let mut initial_height = None;
    let mut reusable_plan = None;
    for (reversed, tall, discarded, passes) in [
        (false, false, false, 1),
        (true, false, false, 0),
        (true, true, true, 1),
        (true, true, false, 1),
        (false, true, false, 0),
    ] {
        let mut scene = Scene::new();
        for index in 0..MAX_TILES {
            let index = if reversed {
                MAX_TILES - 1 - index
            } else {
                index
            };
            let x = (index % 8) as f64 * 24.;
            let y = (index / 8) as f64 * 24.;
            let h = if tall && index == MAX_TILES - 1 {
                128.
            } else {
                20.
            };
            let clip = Rect::new(x, y, x + 20., y + h);
            scene.push_layer(
                peniko::BlendMode::default(),
                0.5,
                Affine::IDENTITY,
                &clip,
                None,
            );
            for (color, rect) in [
                (peniko::Color::WHITE, clip),
                (
                    peniko::Color::from_rgb8(index as u8 * 3, 20, 90),
                    Rect::new(x + 2., y + 2., x + 18., y + h - 2.),
                ),
            ] {
                scene.fill(peniko::Fill::NonZero, Affine::IDENTITY, color, None, &rect);
            }
            scene.pop_layer();
        }
        if discarded {
            let plan = atlas
                .plan_scene_frame(&scene, size, [0.; 4], false)
                .unwrap();
            drop(atlas.encode_scene_plan(plan).unwrap());
            assert_eq!(atlas.batch_stats().layer_color_passes, 1);
            let cached = atlas.layer_atlas.as_ref().unwrap();
            assert_eq!(cached.target.as_ref().map(|t| t.size[1]), initial_height);
            assert_eq!(cached.committed_slots.len(), MAX_TILES);
            let (plan, expected) = reusable_plan.take().unwrap();
            let commands = atlas.encode_scene_plan(plan).unwrap();
            assert_eq!(atlas.read_frame(commands, size).unwrap(), expected);
            assert_eq!(atlas.batch_stats().layer_color_passes, 0);
            continue;
        }
        let actual = atlas.render_scene(&scene, size, [0.; 4], false).unwrap();
        let expected = separate.render_scene(&scene, size, [0.; 4], false).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(atlas.batch_stats().layer_color_passes, passes);
        assert_eq!(atlas.batch_stats().layer_atlas_instance_writes, passes);
        if reversed && !tall {
            let plan = atlas
                .plan_scene_frame(&scene, size, [0.; 4], false)
                .unwrap();
            reusable_plan = Some((plan, expected));
        }
        let atlas = atlas.layer_atlas.as_ref().unwrap();
        assert_eq!(atlas.committed_slots.len(), MAX_TILES);
        let height = atlas.target.as_ref().unwrap().size[1];
        let first_height = *initial_height.get_or_insert(height);
        assert_eq!(height > first_height, tall);
    }
}

#[test]
#[ignore = "requires a working wgpu adapter"]
fn atlas_growth_copies_only_the_retained_tile_at_its_existing_origin() {
    use kurbo::{Affine, Rect};
    use peniko::{BlendMode, Color, Fill};
    use plico_renderer::Scene;

    let first = Rect::new(0., 0., 64., 32.);
    let retained = Rect::new(72., 0., 136., 32.);
    let new = Rect::new(0., 40., 64., 140.);
    let layered = |layers: [(Rect, Color); 2]| {
        let mut scene = Scene::new();
        for (rect, color) in layers {
            scene.push_layer(BlendMode::default(), 0.5, Affine::IDENTITY, &rect, None);
            scene.fill(Fill::NonZero, Affine::IDENTITY, Color::WHITE, None, &rect);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                color,
                None,
                &rect.inset(-3.),
            );
            scene.pop_layer();
        }
        scene
    };
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    let size = [160, 160];
    let background = [0.1, 0.12, 0.4, 1.];
    let initial = layered([
        (first, Color::BLACK),
        (retained, Color::from_rgb8(8, 34, 100)),
    ]);
    renderer
        .render_scene(&initial, size, background, false)
        .unwrap();
    assert_eq!(renderer.batch_stats().layer_atlas_copied_pixels, 0);
    let atlas = renderer.layer_atlas.as_ref().unwrap();
    let [old_width, old_height] = atlas.target.as_ref().unwrap().size;
    let [x, y, width, height] = atlas.committed[1].rect;
    assert_ne!([x, y], [0, 0]);

    let changed = layered([
        (retained, Color::from_rgb8(8, 34, 100)),
        (new, Color::BLACK),
    ]);
    let actual = renderer
        .render_scene(&changed, size, background, false)
        .unwrap();
    let expected = separate
        .render_scene(&changed, size, background, false)
        .unwrap();
    assert_eq!(actual, expected);
    let stats = renderer.batch_stats();
    let original_pixels = u64::from(old_width) * u64::from(old_height);
    assert_eq!(
        stats.layer_atlas_copied_pixels,
        u64::from(width) * u64::from(height)
    );
    assert!(stats.layer_atlas_copied_pixels < original_pixels);
    eprintln!(
        "atlas growth: {} retained pixels out of {original_pixels}",
        stats.layer_atlas_copied_pixels
    );
}
