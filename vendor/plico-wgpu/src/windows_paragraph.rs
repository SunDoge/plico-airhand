use crate::{Error, Renderer, Result};
pub use plico_text::WindowsTextCacheStats;
use plico_text::{ParagraphRequest, TextSystem};
use std::{rc::Rc, sync::Arc};
type RunImages = Vec<(peniko::ImageData, [i32; 2])>;
impl Renderer {
    /// Inspect the native layout and raster cache.
    pub fn windows_text_cache_stats(&self) -> WindowsTextCacheStats {
        self.paragraphs
            .as_ref()
            .map_or_else(Default::default, TextSystem::cache_stats)
    }
    pub(crate) fn windows_paragraph_images(
        &mut self,
        request: Arc<ParagraphRequest>,
        scale: f64,
        phase: f64,
        unhinted: bool,
        visible: impl FnOnce([f32; 4]) -> bool,
    ) -> Result<Option<Rc<RunImages>>> {
        self.text_system()?
            .paragraph_images(request, scale, phase, unhinted, visible)
            .map_err(|source| Error::Paragraph { source })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
