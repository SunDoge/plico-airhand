use crate::{Error, Renderer, Result};
pub use plico_text::MacosTextCacheStats;
use plico_text::PreparedParagraph;
use plico_text::{ParagraphRequest, TextSystem};
use std::sync::Arc;
impl Renderer {
    /// Inspect the native layout and raster cache.
    pub fn macos_text_cache_stats(&self) -> MacosTextCacheStats {
        self.paragraphs
            .as_ref()
            .map_or_else(Default::default, TextSystem::cache_stats)
    }
    pub(crate) fn macos_paragraph_images(
        &mut self,
        request: Arc<ParagraphRequest>,
        scale: f64,
        phase: f64,
        clip: [f64; 4],
    ) -> Result<PreparedParagraph> {
        self.text_system()?
            .paragraph_images(request, scale, phase, clip)
            .map_err(|source| Error::Paragraph { source })
    }
}
#[cfg(test)]
mod gpu_tests {
    use plico_renderer::TextContext;
    use plico_text::TextAlign;

    use super::*;
    fn metal_renderer() -> Renderer {
        let renderer = pollster::block_on(Renderer::new()).unwrap();
        assert_eq!(renderer.adapter_info().backend, wgpu::Backend::Metal);
        eprintln!("native Metal adapter: {:?}", renderer.adapter_info());
        renderer
    }
    #[test]
    #[ignore = "requires a macOS GPU adapter and installed system fonts"]
    fn scrolling_native_line_reuses_cpu_raster_and_gpu_upload() {
        let mut renderer = metal_renderer();
        let request = Arc::new(ParagraphRequest {
            font_revision: 0,
            raster_scale_hint: None,
            raster_unhinted: false,
            text: "Scrolling UI".into(),
            font_size: 20.,
            font_weight: 500.,
            italic: false,
            tabular_nums: false,
            letter_spacing: 0.,
            line_height: None,
            align: TextAlign::Start,
            color: [20, 30, 40, 255],
            runs: Arc::from([]),
            family: "system-ui".into(),
            width: None,
            wrap: false,
            break_all: false,
            max_lines: 0,
            ellipsis: false,
        });
        let mut calls = None;
        for offset in 0..8 {
            use plico_renderer::{PaintCommand, PaintShape, Scene};
            let mut scene = Scene::new();
            scene.commands.push(PaintCommand::PushClip {
                transform: kurbo::Affine::IDENTITY,
                clip: PaintShape::record(&kurbo::Rect::new(10., 10., 90., 40.), 0.1),
            });
            scene.commands.push(PaintCommand::Paragraph {
                request: request.clone(),
                transform: kurbo::Affine::translate((12.25, 12. - f64::from(offset))),
            });
            scene.commands.push(PaintCommand::PopLayer);
            let pixels = renderer
                .render_scene(&scene, [128, 64], [1.; 4], false)
                .unwrap();
            assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[0] < 200));
            let current = (
                renderer.macos_text_cache_stats().rasterizations,
                renderer.image_cache_stats().2,
            );
            if let Some(first) = calls {
                assert_eq!(
                    current, first,
                    "scrolling should only change draw geometry/clip"
                );
            } else {
                assert!(current.0 > 0 && current.1 > 0);
                calls = Some(current);
            }
        }
    }

    #[test]
    #[ignore = "requires a macOS GPU adapter and installed system fonts"]
    fn fractional_line_limit_matches_an_explicit_clip_of_only_visible_content() {
        let mut renderer = metal_renderer();
        let make = |text: &str, max_lines| {
            Arc::new(ParagraphRequest {
                font_revision: 0,
                raster_scale_hint: None,
                raster_unhinted: false,
                text: text.into(),
                font_size: 20.,
                font_weight: 500.,
                italic: false,
                tabular_nums: false,
                letter_spacing: 0.,
                line_height: Some((7.3, false)),
                align: TextAlign::Start,
                color: [20, 30, 40, 255],
                runs: Arc::from([]),
                family: "system-ui".into(),
                width: Some(240.),
                wrap: true,
                break_all: false,
                max_lines,
                ellipsis: false,
            })
        };
        let transform = kurbo::Affine::new([1.25, 0., 0., 1.25, 20.25, 10.]);
        let mut limited = plico_renderer::Scene::new();
        limited
            .commands
            .push(plico_renderer::PaintCommand::Paragraph {
                request: make("SSSS\nhidden", 1),
                transform,
            });
        let pixels = renderer
            .render_scene(&limited, [360, 100], [1.; 4], false)
            .unwrap();
        let mut reference = plico_renderer::Scene::new();
        reference
            .commands
            .push(plico_renderer::PaintCommand::PushClip {
                transform: kurbo::Affine::IDENTITY,
                clip: plico_renderer::PaintShape::record(
                    &kurbo::Rect::new(0., 0., 360., 10. + 7.3 * 1.25),
                    0.1,
                ),
            });
        reference
            .commands
            .push(plico_renderer::PaintCommand::Paragraph {
                request: make("SSSS", 0),
                transform,
            });
        reference
            .commands
            .push(plico_renderer::PaintCommand::PopLayer);
        assert_eq!(
            pixels,
            renderer
                .render_scene(&reference, [360, 100], [1.; 4], false)
                .unwrap()
        );
    }
    #[test]
    #[ignore = "requires a macOS GPU adapter and installed system fonts"]
    fn coretext_scene_pixels_survive_reuse_damage_and_cache_trim() {
        let mut renderer = metal_renderer();
        let mut text = TextContext::new();
        renderer.configure_text(&mut text, 1.25).unwrap();
        assert_eq!(text.raster_backend_name(), plico_text::TextSystem::BACKEND);
        let request = Arc::new(ParagraphRequest {
            font_revision: 0,
            raster_scale_hint: None,
            raster_unhinted: false,
            text: "CoreText S 中文 日本語🙂".into(),
            font_size: 20.,
            font_weight: 500.,
            italic: false,
            tabular_nums: false,
            letter_spacing: 0.25,
            line_height: None,
            align: TextAlign::Start,
            color: [20, 30, 40, 255],
            runs: Arc::from([]),
            family: "system-ui".into(),
            width: Some(240.),
            wrap: true,
            break_all: false,
            max_lines: 0,
            ellipsis: false,
        });
        let mut scene = plico_renderer::Scene::new();
        scene
            .commands
            .push(plico_renderer::PaintCommand::Paragraph {
                request,
                transform: kurbo::Affine::new([1.25, 0., 0., 1.25, 20.25, 15.]),
            });
        let first = renderer
            .render_scene(&scene, [360, 150], [1.; 4], false)
            .unwrap();
        assert!(
            first
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] < 200 && p[1] < 200 && p[2] < 200)
        );
        let calls = renderer.macos_text_cache_stats().rasterizations;
        assert!(calls > 0);
        assert_eq!(
            renderer
                .render_scene(&scene, [360, 150], [1.; 4], true)
                .unwrap(),
            first
        );
        assert_eq!(renderer.macos_text_cache_stats().rasterizations, calls);
        renderer.trim_text_cache();
        assert_eq!(renderer.macos_text_cache_stats().rasters, 0);
        assert_eq!(
            renderer
                .render_scene(&scene, [360, 150], [1.; 4], true)
                .unwrap(),
            first
        );
        assert!(renderer.macos_text_cache_stats().rasterizations > calls);
    }
}
