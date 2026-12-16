//! Install the native paragraph service and share its cache with scene preparation.
use crate::{Error, Renderer, Result};
use plico_renderer::TextContext;
#[cfg(target_os = "linux")]
pub use plico_text::ParagraphCacheStats;
use plico_text::{TextSystem, valid_device_scale};
#[cfg(target_os = "linux")]
use {
    plico_text::{ParagraphRequest, text::atlas::GlyphLayout},
    std::{rc::Rc, sync::Arc},
};

impl Renderer {
    pub(crate) fn text_system(&mut self) -> Result<&mut TextSystem> {
        if self.paragraphs.is_none() {
            self.paragraphs =
                Some(TextSystem::new().map_err(|source| Error::Paragraph { source })?);
        }
        Ok(self.paragraphs.as_mut().unwrap())
    }

    /// Install the same platform layout service used by the compositor.
    pub fn configure_text(&mut self, text: &mut TextContext, scale: f64) -> Result<()> {
        if !valid_device_scale(scale) {
            return Err(Error::InvalidInput {
                reason: "invalid system text device scale".into(),
            });
        }
        let mut engine = self.text_system()?.clone();
        engine.set_device_scale(scale);
        text.set_paragraph_engine(Box::new(engine));
        self.install_positioned_ink_measurer(text);
        self.invalidate_native_text_scene();
        Ok(())
    }

    fn invalidate_native_text_scene(&mut self) {
        self.prepared_cache.clear();
        self.invalidate_scene_damage();
    }

    /// Release derived layout/atlas storage. Registered fonts and live paragraphs survive.
    pub fn trim_text_cache(&mut self) {
        if let Some(system) = &mut self.paragraphs {
            system.clear();
        }
        #[cfg(target_os = "linux")]
        self.trim_native_atlas();
        self.invalidate_native_text_scene();
    }
}

#[cfg(target_os = "linux")]
impl Renderer {
    pub(crate) fn paragraph_generation(&self) -> Option<u64> {
        self.paragraphs.as_ref().map(TextSystem::generation)
    }

    /// Inspect layout memory separately from the glyph atlas.
    pub fn paragraph_cache_stats(&self) -> ParagraphCacheStats {
        self.paragraphs
            .as_ref()
            .map_or_else(Default::default, TextSystem::cache_stats)
    }

    #[tracing::instrument(
        level = "debug",
        target = "plico::perf",
        name = "wgpu.paragraph",
        skip_all
    )]
    pub(crate) fn paragraph_layout(
        &mut self,
        request: Arc<ParagraphRequest>,
        scale: f64,
    ) -> Result<Rc<GlyphLayout>> {
        self.text_system()?
            .glyph_layout(request, scale)
            .map_err(|source| Error::Paragraph { source })
    }

    pub(crate) fn prefetch_motion_font(
        &mut self,
        request: &ParagraphRequest,
        density: f64,
        previous: &GlyphLayout,
    ) {
        if let Some(system) = &mut self.paragraphs {
            system.prefetch_motion_font(request, density, previous);
        }
    }

    pub(crate) fn begin_font_prefetch(&mut self) {
        if let Some(system) = &mut self.paragraphs {
            system.begin_font_prefetch();
        }
    }
}
