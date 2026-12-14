use super::Renderer;

#[test]
#[ignore = "requires a working wgpu adapter"]
fn positioned_glyph_cards_keep_rasters_for_integer_motion() {
    use crate::Draw;
    use kurbo::Affine;
    use plico_renderer::Scene;

    let cards = positioned_glyph_cards(4, "M");
    let changed = positioned_glyph_cards(4, "W");
    let size = [352, 48];
    let mut atlas = pollster::block_on(Renderer::new()).unwrap();
    let mut separate = pollster::block_on(Renderer::new()).unwrap();
    separate.force_separate_layers = true;
    // Exercise the standalone image fallback in the reference renderer.
    separate.positioned_glyph_atlas_height = 1;
    let prepared = atlas.prepare_scene(&cards, size).unwrap();
    let layers = prepared.draw_iter().filter_map(|draw| match draw {
        Draw::Layer(layer) => Some(layer),
        _ => None,
    });
    assert_eq!(layers.clone().count(), 4);
    for layer in layers {
        assert_eq!(layer.scene.draw_iter().len(), 8);
        assert!(
            layer
                .scene
                .draw_iter()
                .all(|draw| matches!(draw, Draw::PositionedGlyph(_)))
        );
    }
    for (cards, y, passes) in [
        (&cards, 0., 1),
        (&cards, 1., 0),
        (&cards, 1.25, 1),
        (&cards, 2., 0),
        (&cards, 3., 0),
        (&changed, 3., 1),
        (&changed, 4., 0),
    ] {
        let mut scene = Scene::new();
        scene.append_cached_scene(cards.clone(), Affine::translate((0., y)));
        let actual = atlas.render_scene(&scene, size, [0.; 4], false).unwrap();
        separate.positioned_glyph_atlas = None;
        let expected = separate.render_scene(&scene, size, [0.; 4], false).unwrap();
        assert!(actual == expected, "frame at offset {y}");
        assert!(actual.as_chunks::<4>().0.iter().any(|px| px[3] != 0));
        assert_eq!(atlas.batch_stats().layer_color_passes, passes, "offset {y}");
    }
}

fn positioned_glyph_cards(count: u32, label: &str) -> plico_renderer::Scene {
    use kurbo::{Affine, Rect};
    use peniko::BlendMode;
    use plico_renderer::{Scene, TextContext, text::layout_text};

    let mut text = TextContext::new();
    let layout = layout_text(&mut text, label, 12.);
    let glyph = text.glyph_scene(&layout);
    let mut cards = Scene::new();
    for i in 0..count {
        let x = 8. + f64::from(i % 4) * 84.;
        let y = f64::from(i / 4) * 40.;
        let clip = Rect::new(x, y + 5., x + 76., y + 35.);
        cards.push_layer(BlendMode::default(), 0.75, Affine::IDENTITY, &clip, None);
        for column in 0..8 {
            cards.append_cached_scene(
                glyph.as_ref().clone(),
                Affine::translate((x + 1. + f64::from(column) * 9., y + 10.)),
            );
        }
        cards.pop_layer();
    }
    cards
}
