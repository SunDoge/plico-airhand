use super::*;
use plico_renderer::{
    FrameSource, GesturePhase, Modifiers, Point, TextContext, UiEvent, WheelDeltaMode, WheelEvent,
};

pub(crate) fn wheel(delta: f64) -> UiEvent {
    UiEvent::Wheel(WheelEvent {
        position: Point { x: 120., y: 100. },
        delta_x: 0.,
        delta_y: delta,
        delta_mode: WheelDeltaMode::Pixel,
        phase: GesturePhase::Changed,
        modifiers: Modifiers::empty(),
    })
}

pub(crate) struct ScrollingCards;

impl plico_tree::TreeView for ScrollingCards {
    fn show(&mut self, ui: &mut plico_tree::Ui<'_>) {
        use plico_tree::prelude::*;

        scroll()
            .size(240., 208.)
            .background(Color::Literal(0xeff3f7))
            .show(ui, |ui| {
                column().height(440.).shrink(0.).gap(4.).show(ui, |ui| {
                    for index in 0..20 {
                        box_()
                            .key(index)
                            .size(230., 18.)
                            .shrink(0.)
                            .radius(3.)
                            .background(Color::Literal(0x184680 + index))
                            .show(ui);
                    }
                });
            });
    }
}

#[test]
#[ignore = "requires a GPU adapter"]
fn layout_scroll_damage_matches_replay_as_overlay_fades_and_returns() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    let clock = plico::VirtualClock::default();
    let mut source = plico_tree::TreeSource::with_clock(ScrollingCards, clock.clone());
    let mut scene = Scene::new();
    let mut text = TextContext::new();
    let size = [240, 208];
    let mut previous = None;
    for (ms, delta) in [
        (0, 0.),
        (0, 4.),
        (800, 0.),
        (900, 0.),
        (1000, 0.),
        (1000, 4.),
    ] {
        clock.set(std::time::Duration::from_millis(ms)).unwrap();
        if delta != 0. {
            assert!(source.handle_event(wheel(delta)).handled);
        }
        source
            .render_frame(&mut scene, &mut text, (size[0], size[1]), 1.)
            .unwrap();
        let actual = renderer.render_scene(&scene, size, [1.; 4], true).unwrap();
        let expected = reference
            .render_scene(&scene, size, [1.; 4], false)
            .unwrap();
        assert!(
            actual == expected,
            "frame at {ms} ms and wheel delta {delta}"
        );
        if ms >= 900 && delta == 0. {
            assert!(
                previous.as_ref() != Some(&actual),
                "fade did not change overlay pixels"
            );
        }
        previous = Some(actual);
    }
}

#[test]
#[ignore = "requires a GPU adapter"]
fn layout_scroll_damage_matches_replay_with_overlay() {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    let logical = (240, 208);
    let background = [1.; 4];
    for scale in [1., 1.25, 2.] {
        let size = [
            (f64::from(logical.0) * scale) as u32,
            (f64::from(logical.1) * scale) as u32,
        ];
        let mut source = plico_tree::TreeSource::new(ScrollingCards);
        let mut text = TextContext::new();
        let mut scene = Scene::new();
        for delta in [0., 4., 4., 4., 4., -4., -4., 0.25, 4.] {
            if delta != 0. {
                assert!(source.handle_event(wheel(delta)).handled);
            }
            source
                .render_frame(&mut scene, &mut text, logical, scale)
                .unwrap();
            let actual = renderer
                .render_scene(&scene, size, background, true)
                .unwrap();
            let expected = reference
                .render_scene(&scene, size, background, false)
                .unwrap();
            assert!(actual == expected, "scale {scale}, wheel delta {delta}");
        }
    }
}

#[test]
#[ignore = "requires a GPU adapter"]
fn layout_scroll_damage_matches_replay_beside_static_text_in_an_outer_clip() {
    use plico_tree::prelude::*;

    struct Catalog(&'static str);
    impl TreeView for Catalog {
        fn show(&mut self, ui: &mut Ui<'_>) {
            row().size(320., 208.).clip(true).show(ui, |ui| {
                column().size(64., 208.).show(ui, |ui| {
                    text(self.0).font_size(13.).show(ui);
                });
                ScrollingCards.show(ui);
            });
        }
    }

    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    let mut text = TextContext::new();
    renderer.configure_text(&mut text, 1.25).unwrap();
    reference
        .configure_text(&mut TextContext::new(), 1.25)
        .unwrap();
    let mut source = TreeSource::new(Catalog("Library"));
    let mut scene = Scene::new();
    let size = [400, 260];
    for (delta, sidebar) in [(0., None), (4., None), (4., Some("Games")), (-4., None)] {
        if let Some(sidebar) = sidebar {
            source.update(|view| view.0 = sidebar);
        }
        if delta != 0. {
            source.handle_event(wheel(delta));
        }
        source
            .render_frame(&mut scene, &mut text, (320, 208), 1.25)
            .unwrap();
        let actual = renderer.render_scene(&scene, size, [1.; 4], true).unwrap();
        let expected = reference
            .render_scene(&scene, size, [1.; 4], false)
            .unwrap();
        assert!(actual == expected, "wheel delta {delta}");
    }
}

pub(crate) struct HorizontalCards {
    pub(crate) direction: plico::Direction,
    pub(crate) vertical: bool,
}

impl plico_tree::TreeView for HorizontalCards {
    fn show(&mut self, ui: &mut plico_tree::Ui<'_>) {
        use plico_tree::{prelude::*, widgets::ScrollAxis};

        let viewport = scroll()
            .axis(ScrollAxis::Horizontal)
            .direction(self.direction)
            .size(240., 208.)
            .background(Color::Literal(0xeff3f7));
        let (viewport, height) = if self.vertical {
            (viewport.both_axes(), 420.)
        } else {
            (viewport, 195.)
        };
        viewport.show(ui, |ui| {
            row()
                .size(492., height)
                .direction(self.direction)
                .shrink(0.)
                .gap(4.)
                .show(ui, |ui| {
                    for index in 0..20 {
                        box_()
                            .key(index)
                            .size(20., height - 7. - (index % 5) as f32 * 20.)
                            .shrink(0.)
                            .radius(3.)
                            .background(Color::Literal(0x184680 + index))
                            .show(ui);
                    }
                });
        });
    }
}

#[test]
#[ignore = "requires a GPU adapter"]
fn horizontal_layout_scroll_damage_matches_replay_with_overlay() {
    check_horizontal_scroll_damage(false);
}

#[test]
#[ignore = "requires a GPU adapter"]
fn diagonal_layout_scroll_damage_matches_replay_with_both_overlays() {
    check_horizontal_scroll_damage(true);
}

fn check_horizontal_scroll_damage(vertical: bool) {
    let mut renderer = pollster::block_on(Renderer::new()).unwrap();
    let mut reference = pollster::block_on(Renderer::new()).unwrap();
    let logical = (240, 208);
    let background = [1.; 4];
    for direction in [plico::Direction::Ltr, plico::Direction::Rtl] {
        let sign = if direction == plico::Direction::Ltr {
            1.
        } else {
            -1.
        };
        for scale in [1., 1.25, 2.] {
            let size = [
                (f64::from(logical.0) * scale) as u32,
                (f64::from(logical.1) * scale) as u32,
            ];
            let mut source = plico_tree::TreeSource::new(HorizontalCards {
                direction,
                vertical,
            });
            let mut text = TextContext::new();
            let mut scene = Scene::new();
            renderer.invalidate_scene_damage();
            for delta in [0., 4., 4., 4., 4., -4., -4., 0.25, 4.] {
                if delta != 0. {
                    let UiEvent::Wheel(mut event) = wheel(0.) else {
                        unreachable!()
                    };
                    event.delta_x = sign * delta;
                    if vertical {
                        event.delta_y = delta;
                    }
                    assert!(source.handle_event(UiEvent::Wheel(event)).handled);
                }
                source
                    .render_frame(&mut scene, &mut text, logical, scale)
                    .unwrap();
                let actual = renderer
                    .render_scene(&scene, size, background, true)
                    .unwrap();
                let expected = reference
                    .render_scene(&scene, size, background, false)
                    .unwrap();
                assert!(
                    actual == expected,
                    "{direction:?}, scale {scale}, wheel delta {delta}"
                );
            }
        }
    }
}
