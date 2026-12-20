use crate::Renderer;
use plico_text::TextSystem;
pub use plico_text::WindowsTextCacheStats;
impl Renderer {
    /// Inspect the native layout and raster cache.
    pub fn windows_text_cache_stats(&self) -> WindowsTextCacheStats {
        self.paragraphs
            .as_ref()
            .map_or_else(Default::default, TextSystem::cache_stats)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use plico_text::ParagraphRequest;
    use std::sync::Arc;
    #[test]
    #[ignore = "requires a Windows GPU adapter and installed system fonts"]
    fn offscreen_paragraphs_do_not_generate_native_coverage() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let request = Arc::new(ParagraphRequest::new("Hello ffi", 16.));
        let mut scene = plico_renderer::Scene::new();
        scene
            .commands
            .push(plico_renderer::PaintCommand::Paragraph {
                request: request.clone(),
                transform: kurbo::Affine::translate((20., 1000.)),
            });
        let prepared = renderer.prepare_scene(&scene, [320, 180]).unwrap();
        assert!(prepared.draws().is_empty());
        assert_eq!(renderer.windows_text_cache_stats().rasterizations, 0);
        scene.commands.clear();
        scene
            .commands
            .push(plico_renderer::PaintCommand::Paragraph {
                request,
                transform: kurbo::Affine::translate((20., 20.)),
            });
        let prepared = renderer.prepare_scene(&scene, [320, 180]).unwrap();
        assert!(!prepared.draws().is_empty());
        assert_eq!(renderer.windows_text_cache_stats().rasterizations, 1);
    }
}
