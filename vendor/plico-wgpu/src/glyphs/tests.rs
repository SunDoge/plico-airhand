use crate::Result;
use kurbo::Rect;
use peniko::ImageData;
use plico_renderer::{PaintCommand, TextContext, text::layout_text};

#[cfg(all(target_os = "linux", feature = "system-text"))]
#[test]
fn cairo_positioned_glyph_working_set_keeps_hundreds_of_rasters() {
    use crate::glyphs::GlyphCache;
    assert_reuses_working_set(GlyphCache::default(), GlyphCache::raster);
}

#[test]
fn swash_positioned_glyph_working_set_keeps_hundreds_of_rasters() {
    #[cfg(not(target_os = "linux"))]
    use crate::glyphs::GlyphCache;
    #[cfg(target_os = "linux")]
    use crate::portable_glyphs::GlyphCache;
    assert_reuses_working_set(GlyphCache::default(), GlyphCache::raster);
}

fn assert_reuses_working_set<C>(
    mut cache: C,
    raster: impl Fn(&mut C, &PaintCommand, Rect) -> Result<Option<(Option<ImageData>, Rect)>>,
) {
    let mut text = TextContext::new();
    let layout = layout_text(&mut text, "M", 18.);
    let scene = text.glyph_scene(&layout);
    let command = scene
        .commands
        .iter()
        .find(|command| matches!(command, PaintCommand::GlyphRun { .. }))
        .unwrap();
    let commands: Vec<_> = (0..512)
        .map(|value| {
            let mut command = command.clone();
            let PaintCommand::GlyphRun { brush, .. } = &mut command else {
                unreachable!();
            };
            *brush = peniko::Brush::Solid(peniko::Color::from_rgba8(
                (value % 256) as u8,
                (value / 256) as u8,
                200,
                255,
            ));
            command
        })
        .collect();
    let clip = Rect::new(-10., -10., 100., 100.);
    let mut read = || {
        commands
            .iter()
            .map(|command| {
                raster(&mut cache, command, clip)
                    .unwrap()
                    .unwrap()
                    .0
                    .unwrap()
                    .data
                    .id()
            })
            .collect::<Vec<_>>()
    };
    let first = read();
    assert_eq!(first, read());
}

#[cfg(all(target_os = "linux", feature = "system-text"))]
#[test]
fn cairo_terminal_positions_reuse_warm_glyphs() {
    let mut cache = crate::glyphs::GlyphCache::default();
    let mut text = TextContext::new();
    let layout = layout_text(&mut text, "Plico", 18.);
    let scene = text.glyph_scene(&layout);
    let command = scene
        .commands
        .iter()
        .find(|command| matches!(command, PaintCommand::GlyphRun { .. }))
        .unwrap();
    let PaintCommand::GlyphRun { glyphs, .. } = command else {
        unreachable!()
    };
    let commands: Vec<_> = (0..48)
        .flat_map(|row| (0..64).map(move |column| (row, column)))
        .map(|(row, column)| {
            let mut command = command.clone();
            let PaintCommand::GlyphRun {
                glyphs: instance,
                transform,
                ..
            } = &mut command
            else {
                unreachable!()
            };
            let cell = glyphs[(row + column) % glyphs.len()];
            *instance = vec![plico_renderer::Glyph { x: 0., ..cell }].into();
            *transform =
                kurbo::Affine::translate((column as f64 * 9., row as f64 * 22.)) * *transform;
            command
        })
        .collect();
    let clip = Rect::new(-50., -50., 650., 1150.);
    let mut render = || {
        let mut pixels = 0usize;
        for command in &commands {
            let (image, _) = cache.raster(command, clip).unwrap().unwrap();
            let image = image.unwrap();
            pixels += image.width as usize * image.height as usize;
        }
        assert!(pixels > 0);
        cache.stats()
    };
    assert_eq!(render(), render());
}
