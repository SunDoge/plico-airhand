//! DirectWrite geometry shared by retained measurement and subsequent painting.
use crate::byte_lru::ByteLru;
#[cfg(test)]
use crate::native_text_engine::Engine;
use crate::{
    Error, Renderer, Result,
    native_text_engine::{layout_request, register_font_asset, rejected, valid_device_scale},
};
use plico_native::windows_text::{
    Alignment, Context, Paragraph as Layout, Rasterized, Request, StyleSpan,
};
use plico_renderer::{
    paragraph::{NativeParagraph, ParagraphError, ParagraphMetrics, ParagraphRequest},
    style::TextAlign,
    text::FontAsset,
};
#[cfg(test)]
use std::cell::RefCell;
use std::{rc::Rc, sync::Arc};

type RunImages = Vec<(peniko::ImageData, [i32; 2])>;
struct Raster {
    paragraph: Rc<Paragraph>,
    coverage: Rc<Rasterized>,
    color: [u8; 4],
    images: Rc<RunImages>,
}

const BYTE_LIMIT: usize = 64 * 1024 * 1024;
/// Windows text cache accounting. Excludes COM allocations, shared GPU image
/// textures and externally retained layouts/images; this is not process RSS.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsTextCacheStats {
    /// Successful application font-file registrations, counted per alias.
    pub font_files: usize,
    /// Font-file bytes copied into DirectWrite, excluding native object overhead.
    /// Source FontAssets remain shared separately with TextContext.
    pub font_copy_bytes: usize,
    /// Cached native layouts.
    pub layouts: usize,
    /// Accounted Rust layout payload.
    pub layout_bytes: usize,
    /// Cached coverage/image pairs, one current tint per geometry/phase.
    pub rasters: usize,
    /// Accounted raw coverage, RGBA and conservatively retained layout payload.
    pub raster_bytes: usize,
    /// Successful native coverage generation calls since provider creation.
    pub rasterizations: u64,
    /// Successful CPU correction/tint calls since provider creation.
    pub colorizations: u64,
}

pub(crate) struct Paragraph {
    request: Arc<ParagraphRequest>,
    layout: Layout,
    scale: f64,
    bytes: usize,
}
impl NativeParagraph for Paragraph {
    fn metrics(&self) -> ParagraphMetrics {
        let m = self.layout.metrics();
        ParagraphMetrics {
            width: m.width,
            height: m.height,
            intrinsic: [m.min_content_width, m.max_content_width],
            baselines: m.baselines,
            first_line_height: self.layout.lines().first().map_or(0., |l| l.height),
        }
    }
    fn hit_test(&self, x: f32, y: f32) -> usize {
        self.layout.hit_test(x, y).unwrap_or_else(|error| {
            tracing::warn!(%error, "DirectWrite hit testing failed");
            0
        })
    }
    fn caret_rect(&self, byte: usize) -> Option<[f32; 4]> {
        self.layout
            .caret_rect(byte, self.scale as f32)
            .ok()
            .map(|[x, y, w, h]| [x, y, x + w, y + h])
    }
    fn selection_rects(&self, range: std::ops::Range<usize>) -> Vec<[f32; 4]> {
        match self.layout.selection_rects(range) {
            Ok(rects) => rects
                .into_iter()
                .map(|[x, y, w, h]| [x, y, x + w, y + h])
                .collect(),
            Err(error) => {
                tracing::warn!(%error, "DirectWrite selection geometry failed");
                Vec::new()
            }
        }
    }
}
pub(crate) struct Cache {
    context: Context,
    entries: ByteLru<(u64, u64), Rc<Paragraph>>,
    font_error: Option<String>,
    fonts: Vec<FontAsset>,
    rasters: ByteLru<(u64, u64, u64, bool), Raster>,
    rasterizations: u64,
    colorizations: u64,
}
impl Cache {
    pub(crate) const ENGINE_NAME: &'static str = "directwrite-wgpu";

    pub(crate) fn new() -> std::result::Result<Self, ParagraphError> {
        Ok(Self {
            context: Context::new().map_err(|e| rejected(e.to_string()))?,
            entries: ByteLru::new(512),
            font_error: None,
            fonts: Vec::new(),
            rasters: ByteLru::new(512),
            rasterizations: 0,
            colorizations: 0,
        })
    }
    #[cfg(test)]
    fn raster(
        &mut self,
        request: Arc<ParagraphRequest>,
        scale: f64,
        phase: f64,
    ) -> std::result::Result<Rc<RunImages>, ParagraphError> {
        let paragraph = self.layout(request.clone(), scale)?;
        self.raster_layout(paragraph, request.color, scale, phase, false)
    }
    fn raster_layout(
        &mut self,
        paragraph: Rc<Paragraph>,
        color: [u8; 4],
        scale: f64,
        phase: f64,
        unhinted: bool,
    ) -> std::result::Result<Rc<RunImages>, ParagraphError> {
        let key = (
            paragraph.request.fingerprint(),
            scale.to_bits(),
            phase.to_bits(),
            unhinted,
        );
        if let Some(raster) = self.rasters.get(&key)
            && Rc::ptr_eq(&raster.paragraph, &paragraph)
            && raster.color == color
        {
            return Ok(raster.images.clone());
        }
        let coverage = match self.rasters.get(&key) {
            Some(raster) if Rc::ptr_eq(&raster.paragraph, &paragraph) => raster.coverage.clone(),
            _ => {
                let coverage = paragraph
                    .layout
                    .rasterize_with_hinting(scale as f32, [phase as f32, 0.], !unhinted)
                    .map_err(|e| rejected(e.to_string()))?;
                self.rasterizations += 1;
                Rc::new(coverage)
            }
        };
        let masks = coverage
            .colorize(color.map(|v| v as f32 / 255.), false)
            .map_err(|e| rejected(e.to_string()))?;
        self.colorizations += 1;
        let mut bytes = paragraph.bytes
            + std::mem::size_of::<Rasterized>()
            + coverage.masks.capacity()
                * std::mem::size_of::<plico_native::windows_text::GlyphMask>()
            + coverage
                .masks
                .iter()
                .map(|m| m.coverage.capacity())
                .sum::<usize>();
        let images: RunImages = masks
            .into_iter()
            .map(|m| {
                bytes += m.rgba.len();
                (
                    peniko::ImageData {
                        data: peniko::Blob::new(Arc::new(m.rgba)),
                        format: peniko::ImageFormat::Rgba8,
                        alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
                        width: m.size[0],
                        height: m.size[1],
                    },
                    m.origin,
                )
            })
            .collect();
        let images = Rc::new(images);
        self.rasters.push(
            key,
            Raster {
                paragraph,
                coverage,
                color,
                images: images.clone(),
            },
            bytes,
            BYTE_LIMIT,
        );
        Ok(images)
    }
    pub(crate) fn layout(
        &mut self,
        request: Arc<ParagraphRequest>,
        scale: f64,
    ) -> std::result::Result<Rc<Paragraph>, ParagraphError> {
        if let Some(error) = &self.font_error {
            return Err(rejected(error.clone()));
        }
        if !valid_device_scale(scale) {
            return Err(rejected("invalid DirectWrite device scale"));
        }
        if request.ellipsis
            && (request.max_lines > 1
                || (request.max_lines == 1 && request.text.contains(['\n', '\r']))
                || (request.wrap && request.max_lines != 1))
        {
            return Err(rejected(
                "DirectWrite multiline ellipsis is not implemented",
            ));
        }
        if request.runs.len() > 4096 {
            return Err(rejected("too many DirectWrite style spans"));
        }
        if request.runs.iter().any(|run| run.line_height.is_some()) {
            return Err(rejected(
                "DirectWrite range line heights are not implemented",
            ));
        }
        if !request.font_weight.is_finite() || !(1. ..=1000.).contains(&request.font_weight) {
            return Err(rejected("invalid DirectWrite font weight"));
        }
        if request.family.len() > 4096 || request.text.len() > 1024 * 1024 {
            return Err(rejected("oversized DirectWrite paragraph request"));
        }
        let geometry = layout_request(&request);
        let key = (geometry.fingerprint(), scale.to_bits());
        if let Some(p) = self.entries.get(&key)
            && *p.request == geometry
        {
            return Ok(p.clone());
        }
        // This adapter accepts an unquoted comma-separated preference list.
        // Reject CSS escaping rather than silently selecting the wrong family.
        if request.family.contains(['\'', '"', '\\']) {
            return Err(rejected(
                "quoted/escaped DirectWrite family lists are not implemented",
            ));
        }
        let candidates: Vec<_> = request.family.split(',').map(str::trim).collect();
        let mut family = None;
        for candidate in candidates {
            if self
                .context
                .resolve_family(&[candidate])
                .map_err(|e| rejected(e.to_string()))?
                .is_some()
            {
                // Keep the authored name: layout resolves its alias once. A
                // canonical name could itself also be another private alias.
                family = Some(candidate);
                break;
            }
        }
        let family =
            family.ok_or_else(|| rejected("no requested DirectWrite font family is installed"))?;
        let mut native = Request::new(&request.text);
        native.family = family;
        native.size = request.font_size;
        native.weight = request.font_weight as u16;
        native.italic = request.italic;
        native.letter_spacing = request.letter_spacing;
        native.rtl = plico_native::windows_text::paragraph_is_rtl(&request.text);
        native.line_height = request.line_height.map(|(value, relative)| {
            if relative {
                value * request.font_size
            } else {
                value
            }
        });
        native.alignment = match request.align {
            TextAlign::Start => Alignment::Start,
            TextAlign::Center => Alignment::Center,
            TextAlign::End => Alignment::End,
            TextAlign::Justify => Alignment::Justify,
        };
        native.wrap = request.wrap && !(request.ellipsis && request.max_lines == 1);
        native.max_lines = if request.ellipsis {
            0
        } else {
            request.max_lines
        };
        native.ellipsis = request.ellipsis;
        native.width = request.width.filter(|w| *w != f32::INFINITY);
        let spans = request
            .runs
            .iter()
            .map(|run| {
                if !run.font_weight.is_finite() || !(1. ..=1000.).contains(&run.font_weight) {
                    return Err(rejected("invalid DirectWrite span weight"));
                }
                Ok(StyleSpan {
                    range: run.range.clone(),
                    size: run.font_size,
                    weight: run.font_weight as u16,
                    italic: run.font_italic,
                    color: Some(run.color),
                })
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let layout = self
            .context
            .layout_spans(&native, &spans)
            .map_err(|e| rejected(e.to_string()))?;
        // Account Rust source/index/line payload conservatively; COM allocations
        // are opaque and are not included in this byte budget.
        let bytes = std::mem::size_of::<Paragraph>()
            + geometry.family.len()
            + geometry.text.len() * (2 + 2 * std::mem::size_of::<usize>())
            + std::mem::size_of::<(usize, u32)>()
            + std::mem::size_of_val(geometry.runs.as_ref())
            + std::mem::size_of_val(layout.lines());
        let p = Rc::new(Paragraph {
            request: Arc::new(geometry),
            layout,
            scale,
            bytes,
        });
        self.entries.push(key, p.clone(), bytes, BYTE_LIMIT);
        Ok(p)
    }

    pub(crate) fn register_font(&mut self, asset: &FontAsset) {
        let context = &mut self.context;
        if let Some(result) = register_font_asset(&mut self.fonts, asset, |bytes, family| {
            context.register_font(bytes, family)
        }) {
            if let Err(error) = result {
                self.font_error = Some(error.to_string());
            }
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.rasters.clear();
        self.entries.clear();
    }
}
impl Renderer {
    /// Inspect DirectWrite coverage work independently of recoloring and uploads.
    pub fn windows_text_cache_stats(&self) -> WindowsTextCacheStats {
        self.native_paragraphs
            .as_ref()
            .map_or_else(WindowsTextCacheStats::default, |cache| {
                let cache = cache.borrow();
                let (layouts, layout_bytes) = cache.entries.stats();
                let (rasters, raster_bytes) = cache.rasters.stats();
                WindowsTextCacheStats {
                    font_files: cache.fonts.len(),
                    font_copy_bytes: cache.fonts.iter().map(|f| f.bytes().len()).sum(),
                    layouts,
                    layout_bytes,
                    rasters,
                    raster_bytes,
                    rasterizations: cache.rasterizations,
                    colorizations: cache.colorizations,
                }
            })
    }
    pub(crate) fn windows_paragraph_images(
        &mut self,
        request: Arc<ParagraphRequest>,
        scale: f64,
        phase: f64,
        unhinted: bool,
        visible: impl FnOnce([f32; 4]) -> bool,
    ) -> Result<Option<Rc<RunImages>>> {
        let mut cache = self.native_text_cache()?.borrow_mut();
        let paragraph = cache
            .layout(request.clone(), scale)
            .map_err(|source| Error::Paragraph { source })?;
        if !visible(paragraph.layout.ink_bounds()) {
            return Ok(None);
        }
        cache
            .raster_layout(paragraph, request.color, scale, phase, unhinted)
            .map(Some)
            .map_err(|source| Error::Paragraph { source })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plico_renderer::paragraph::ParagraphEngine;
    #[test]
    fn app_font_registration_is_deduplicated_and_survives_cache_trim() {
        let cache = Rc::new(RefCell::new(Cache::new().unwrap()));
        let mut engine = Engine {
            cache: cache.clone(),
            scale: 1.,
        };
        let asset = FontAsset::from_static(include_bytes!(
            "../../../backend/examples/web-preview/public/DejaVuSans.ttf"
        ))
        .with_family("Plico Windows Asset");
        engine.register_font(&asset);
        engine.register_font(&asset.clone());
        assert_eq!(cache.borrow().fonts.len(), 1);
        let mut declaration = (*request()).clone();
        declaration.family = "Plico Windows Asset".into();
        let first = engine.layout(Arc::new(declaration.clone())).unwrap();
        assert!(first.metrics().width > 0.);
        engine.clear();
        assert_eq!(cache.borrow().fonts.len(), 1);
        assert!(first.caret_rect(2).is_some());
        assert!(
            !cache
                .borrow_mut()
                .raster(Arc::new(declaration), 1., 0.)
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    #[ignore = "requires a Windows GPU adapter and installed system fonts"]
    fn offscreen_paragraphs_do_not_generate_native_coverage() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let request = request();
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
    fn request() -> Arc<ParagraphRequest> {
        Arc::new(crate::native_text_engine::test_request("Hello ffi", 400.))
    }
    #[test]
    fn shared_native_layout_reuses_color_independent_geometry() {
        let mut cache = Cache::new().unwrap();
        let request = request();
        let first = cache.layout(request.clone(), 1.).unwrap();
        let mut colored = (*request).clone();
        colored.color = [255, 0, 0, 255];
        assert!(Rc::ptr_eq(
            &first,
            &cache.layout(Arc::new(colored), 1.).unwrap()
        ));
        let metrics = first.metrics();
        assert!(metrics.width > 0. && metrics.intrinsic[1] >= metrics.intrinsic[0]);
        let caret = first.caret_rect(2).unwrap();
        assert_eq!(caret[2] - caret[0], 1.);
        let scaled = cache.layout(request, 2.).unwrap();
        let caret = scaled.caret_rect(2).unwrap();
        assert_eq!(caret[2] - caret[0], 0.5);
        cache.clear();
        assert_eq!(cache.entries.stats().1, 0);
        assert!(first.caret_rect(2).is_some());
    }
    #[test]
    fn alignment_is_part_of_the_shared_geometry_and_raster_request() {
        let mut cache = Cache::new().unwrap();
        let mut declaration = (*request()).clone();
        declaration.width = Some(240.);
        let start = cache.layout(Arc::new(declaration.clone()), 1.).unwrap();
        declaration.align = TextAlign::End;
        let declaration = Arc::new(declaration);
        let end = cache.layout(declaration.clone(), 1.).unwrap();
        assert!(!Rc::ptr_eq(&start, &end));
        assert!(end.caret_rect(0).unwrap()[0] > start.caret_rect(0).unwrap()[0]);
        let images = cache.raster(declaration, 1., 0.).unwrap();
        assert!(!images.is_empty());
        assert!(images[0].1[0] as f32 >= end.caret_rect(0).unwrap()[0] - 2.);
    }
    #[test]
    fn rtl_base_direction_reaches_native_editing_and_paint_geometry() {
        let mut cache = Cache::new().unwrap();
        let mut declaration = (*request()).clone();
        declaration.text = "مرحبا".into();
        declaration.width = Some(240.);
        let declaration = Arc::new(declaration);
        let paragraph = cache.layout(declaration.clone(), 1.).unwrap();
        let first = paragraph.caret_rect(0).unwrap();
        let end = paragraph.caret_rect(declaration.text.len()).unwrap();
        assert!(first[0] > end[0]);
        assert!(end[0] > 120.);
        let images = cache.raster(declaration, 1., 0.).unwrap();
        assert!(!images.is_empty());
        assert!(images.iter().all(|(_, origin)| origin[0] > 100));
    }
    #[test]
    fn relative_and_absolute_line_heights_produce_the_same_geometry() {
        let mut cache = Cache::new().unwrap();
        let mut declaration = (*request()).clone();
        declaration.text = "Hello\nWorld".into();
        declaration.line_height = Some((2., true));
        let relative = cache.layout(Arc::new(declaration.clone()), 1.).unwrap();
        declaration.line_height = Some((32., false));
        let absolute = cache.layout(Arc::new(declaration), 1.).unwrap();
        assert_eq!(relative.metrics().height, absolute.metrics().height);
        assert_eq!(relative.metrics().baselines, absolute.metrics().baselines);
        assert_eq!(relative.metrics().first_line_height, 32.);
        assert_eq!(relative.caret_rect(6), absolute.caret_rect(6));
    }
    #[test]
    fn character_spacing_is_forwarded_to_shared_geometry_and_rasterization() {
        let mut cache = Cache::new().unwrap();
        let mut declaration = (*request()).clone();
        declaration.text = "MMMM".into();
        let natural = cache.layout(Arc::new(declaration.clone()), 1.).unwrap();
        declaration.letter_spacing = 3.;
        let declaration = Arc::new(declaration);
        let spaced = cache.layout(declaration.clone(), 1.).unwrap();
        assert!(spaced.metrics().width > natural.metrics().width);
        assert!(!Rc::ptr_eq(&natural, &spaced));
        assert!(spaced.caret_rect(2).unwrap()[0] > natural.caret_rect(2).unwrap()[0]);
        assert!(!cache.raster(declaration, 1., 0.).unwrap().is_empty());
    }
    #[test]
    fn style_spans_update_native_geometry_and_reject_unimplemented_overrides() {
        let mut cache = Cache::new().unwrap();
        let mut declaration = (*request()).clone();
        declaration.text = "Small LARGE".into();
        let natural = cache.layout(Arc::new(declaration.clone()), 1.).unwrap();
        let mut run = plico_renderer::text::TextRun {
            range: 6..11,
            font_size: 40.,
            font_weight: 700.,
            font_italic: true,
            line_height: None,
            strikethrough: false,
            color: declaration.color,
        };
        declaration.runs = Arc::from([run.clone()]);
        let styled = cache.layout(Arc::new(declaration.clone()), 1.).unwrap();
        assert!(styled.metrics().height > natural.metrics().height);
        assert!(styled.metrics().width > natural.metrics().width);
        assert!(
            !cache
                .raster(Arc::new(declaration.clone()), 1., 0.)
                .unwrap()
                .is_empty()
        );
        run.color = [255, 0, 0, 255];
        declaration.runs = Arc::from([run.clone()]);
        let images = cache.raster(Arc::new(declaration.clone()), 1., 0.).unwrap();
        assert!(images.iter().any(|(image, _)| {
            image
                .data
                .data()
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] > 0 && p[1] == 0 && p[2] == 0 && p[3] > 0)
        }));
        run.line_height = Some((2., true));
        declaration.runs = Arc::from([run]);
        assert!(cache.layout(Arc::new(declaration), 1.).is_err());
    }
    #[test]
    fn single_line_ellipsis_updates_native_geometry_and_paint() {
        let mut cache = Cache::new().unwrap();
        let mut declaration = (*request()).clone();
        declaration.text = "A sufficiently long label to truncate".into();
        declaration.max_lines = 1;
        declaration.ellipsis = true;
        declaration.width = Some(100.);
        let declaration = Arc::new(declaration);
        let paragraph = cache.layout(declaration.clone(), 1.).unwrap();
        assert!(paragraph.layout.lines()[0].trimmed);
        assert!(
            !cache
                .raster(declaration.clone(), 1., 0.)
                .unwrap()
                .is_empty()
        );
        let mut invalid = (*declaration).clone();
        invalid.max_lines = 2;
        assert!(cache.layout(Arc::new(invalid), 1.).is_err());
    }
    #[test]
    fn clip_only_limits_retain_native_source_and_only_draw_visible_lines() {
        let mut cache = Cache::new().unwrap();
        let mut declaration = (*request()).clone();
        declaration.text = "First\nSecond\nHidden".into();
        declaration.max_lines = 2;
        let declaration = Arc::new(declaration);
        let paragraph = cache.layout(declaration.clone(), 1.).unwrap();
        assert_eq!(paragraph.layout.lines().len(), 2);
        assert!(paragraph.caret_rect(declaration.text.len()).is_none());
        assert!(!cache.raster(declaration, 1., 0.).unwrap().is_empty());
    }
    #[test]
    fn native_run_images_reuse_phase_and_reject_unsupported_requests() {
        let mut cache = Cache::new().unwrap();
        let request = request();
        let images = cache.raster(request.clone(), 1., 0.25).unwrap();
        assert!(!images.is_empty());
        assert_eq!((cache.rasterizations, cache.colorizations), (1, 1));
        assert!(Rc::ptr_eq(
            &images,
            &cache.raster(request.clone(), 1., 0.25).unwrap()
        ));
        assert_eq!((cache.rasterizations, cache.colorizations), (1, 1));
        let mut recolored = (*request).clone();
        recolored.color = [255, 0, 0, 255];
        let red = cache.raster(Arc::new(recolored), 1., 0.25).unwrap();
        assert_eq!((cache.rasterizations, cache.colorizations), (1, 2));
        assert!(!Rc::ptr_eq(&images, &red));
        assert_eq!(cache.rasters.stats().0, 1);
        assert_eq!(red[0].0.width, images[0].0.width);
        assert_eq!(red[0].0.height, images[0].0.height);
        assert_ne!(red[0].0.data.data(), images[0].0.data.data());
        assert!(!Rc::ptr_eq(
            &images,
            &cache.raster(request.clone(), 1., 0.5).unwrap()
        ));
        assert!(cache.rasters.stats().1 <= BYTE_LIMIT);
        let mut unsupported = (*request).clone();
        unsupported.ellipsis = true;
        assert!(cache.layout(Arc::new(unsupported), 1.).is_err());
        cache.clear();
        assert_eq!(cache.rasters.stats(), (0, 0));
        assert!(!images[0].0.data.data().is_empty());
    }
}
