use plico_renderer::{
    paragraph::{NativeParagraph, ParagraphEngine, ParagraphError, ParagraphRequest},
    text::{FontAsset, TextContext},
};
use std::{cell::RefCell, rc::Rc, sync::Arc};

pub(crate) struct Engine {
    pub(crate) cache: Rc<RefCell<Cache>>,
    pub(crate) scale: f64,
}

impl ParagraphEngine for Engine {
    fn set_device_scale(&mut self, scale: f64) -> bool {
        if self.scale == scale || !valid_device_scale(scale) {
            return false;
        }
        self.scale = scale;
        true
    }

    fn supports_editing(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        Cache::ENGINE_NAME
    }

    fn layout(
        &mut self,
        request: Arc<ParagraphRequest>,
    ) -> Result<Rc<dyn NativeParagraph>, ParagraphError> {
        let mut cache = self.cache.borrow_mut();
        #[cfg(target_os = "macos")]
        let paragraph = cache.layout(request)?;
        #[cfg(not(target_os = "macos"))]
        let paragraph = cache.layout(request, self.scale)?;
        Ok(paragraph)
    }

    fn register_font(&mut self, asset: &FontAsset) {
        self.cache.borrow_mut().register_font(asset);
    }

    fn clear(&mut self) {
        self.cache.borrow_mut().clear();
    }
}

/// Base tint is paint-only; run colors still define native shaping boundaries.
pub(crate) fn layout_request(request: &ParagraphRequest) -> ParagraphRequest {
    ParagraphRequest {
        color: [0; 4],
        ..request.clone()
    }
}

/// Record an application font only after the platform accepts it.
/// A duplicate returns None so the caller can leave its derived caches intact.
pub(crate) fn register_font_asset<E>(
    registered: &mut Vec<FontAsset>,
    asset: &FontAsset,
    add: impl FnOnce(&[u8], Option<&str>) -> Result<(), E>,
) -> Option<Result<(), E>> {
    if registered.iter().any(|font| {
        font.family() == asset.family()
            && if cfg!(target_os = "macos") {
                std::ptr::eq(font.bytes(), asset.bytes())
            } else {
                font.bytes() == asset.bytes()
            }
    }) {
        return None;
    }
    Some(add(asset.bytes(), asset.family()).map(|()| registered.push(asset.clone())))
}

#[cfg(all(test, any(target_os = "macos", target_os = "windows")))]
pub(crate) fn test_request(text: &str, weight: f32) -> ParagraphRequest {
    use plico_renderer::style::TextAlign;
    ParagraphRequest {
        font_revision: 0,
        raster_scale_hint: None,
        raster_unhinted: false,
        text: text.into(),
        font_size: 16.,
        font_weight: weight,
        italic: false,
        letter_spacing: 0.,
        line_height: None,
        align: TextAlign::Start,
        color: [20, 30, 40, 255],
        runs: Arc::from([]),
        family: "system-ui".into(),
        width: None,
        wrap: true,
        max_lines: 0,
        ellipsis: false,
    }
}

pub(crate) fn valid_device_scale(scale: f64) -> bool {
    scale.is_finite() && scale > 0. && scale <= 8.
}

pub(crate) fn rejected(message: impl Into<String>) -> ParagraphError {
    ParagraphError {
        message: message.into(),
    }
}

#[cfg(target_os = "macos")]
pub(crate) use crate::macos_paragraph::Cache;
#[cfg(target_os = "linux")]
pub(crate) use crate::paragraph::Cache;
#[cfg(target_os = "windows")]
pub(crate) use crate::windows_paragraph::Cache;

impl crate::Renderer {
    pub(crate) fn native_text_cache(&mut self) -> crate::Result<&Rc<RefCell<Cache>>> {
        let slot = &mut self.native_paragraphs;
        if let Some(cache) = slot {
            return Ok(cache);
        }

        #[cfg(target_os = "macos")]
        let cache = Cache::new();
        #[cfg(not(target_os = "macos"))]
        let cache = Cache::new().map_err(|source| crate::Error::Paragraph { source })?;
        Ok(slot.insert(Rc::new(RefCell::new(cache))))
    }

    /// Clear derived system text storage. Registered fonts and live layouts remain valid.
    pub fn trim_text_cache(&mut self) {
        if let Some(cache) = &self.native_paragraphs {
            cache.borrow_mut().clear();
        }
        #[cfg(target_os = "linux")]
        self.trim_native_atlas();
        self.invalidate_native_text_scene();
    }

    /// Install the system text provider before layout and after DPI changes.
    /// Layout errors are available through `TextContext::take_native_paragraph_error`.
    pub fn configure_text(&mut self, text: &mut TextContext, scale: f64) -> crate::Result<()> {
        if !valid_device_scale(scale) {
            let reason = if cfg!(target_os = "macos") {
                "invalid CoreText device scale"
            } else {
                "invalid system text device scale"
            };
            return Err(crate::Error::InvalidInput {
                reason: reason.into(),
            });
        }
        #[cfg(target_os = "linux")]
        self.invalidate_native_text_scene();
        let cache = self.native_text_cache()?.clone();
        #[cfg(target_os = "windows")]
        self.invalidate_native_text_scene();
        text.set_paragraph_engine(Box::new(Engine { cache, scale }));
        self.install_positioned_ink_measurer(text);
        #[cfg(target_os = "macos")]
        self.invalidate_native_text_scene();
        Ok(())
    }

    pub(crate) fn invalidate_native_text_scene(&mut self) {
        self.prepared_cache.clear();
        self.invalidate_scene_damage();
    }
}
