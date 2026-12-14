//! Shared measurement/drawing cache. Geometry and paint retain the same native layout.
use crate::byte_lru::ByteLru;
use crate::{
    Error, Renderer, Result,
    native_text_engine::{layout_request, register_font_asset, rejected},
};
use plico_native::text::{
    TextRequest,
    atlas::{GlyphLayout, LayoutContext},
};
use plico_renderer::{
    paragraph::{
        NativeParagraph, ParagraphError, ParagraphGeometry, ParagraphMetrics, ParagraphRequest,
    },
    text::FontAsset,
};
use std::{cell::OnceCell, num::NonZeroUsize, rc::Rc, sync::Arc};
const PARAGRAPH_BYTES: usize = 64 * 1024 * 1024;
/// Accounted cache payload, not native-library allocation size or process RSS.
#[derive(Clone, Copy, Debug, Default)]
pub struct ParagraphCacheStats {
    /// Native layouts owned by the cache (external retained references excluded).
    pub layouts: usize,
    /// Rust-owned glyph/source/request payload retained by these entries.
    pub rust_payload_bytes: usize,
    /// Registered application font/alias pairs.
    pub fonts: usize,
    /// Font bytes retained by registered assets, conservatively counted per alias.
    pub font_bytes: usize,
    /// Successful full-request cache hits.
    pub hits: u64,
    /// Layout requests requiring native shaping, including rejected requests.
    pub misses: u64,
    /// Entries evicted by count, bytes or replacement (explicit trim excluded).
    pub evictions: u64,
}
pub(crate) struct Cache {
    context: LayoutContext,
    entries: ByteLru<(u64, u64), Rc<Paragraph>>,
    prefetched: lru::LruCache<FontsetKey, ()>,
    can_prefetch: bool,
    asset_error: Option<String>,
    generation: u64,
    fonts: Vec<FontAsset>,
    stats: ParagraphCacheStats,
    byte_limit: usize,
}

#[derive(PartialEq, Eq, Hash)]
struct FontsetKey {
    family: Arc<str>,
    weight: u16,
    italic: bool,
    pixels: u64,
}
pub(crate) struct Paragraph {
    request: Arc<ParagraphRequest>,
    layout: Rc<GlyphLayout>,
    geometry: OnceCell<ParagraphGeometry>,
    intrinsic: OnceCell<[f32; 2]>,
}
impl NativeParagraph for Paragraph {
    fn metrics(&self) -> ParagraphMetrics {
        let intrinsic = self
            .intrinsic
            .get_or_init(|| self.layout.intrinsic_widths().map(|width| width as f32));
        self.geometry().with_intrinsic_widths(*intrinsic)
    }
    fn geometry(&self) -> ParagraphGeometry {
        *self.geometry.get_or_init(|| {
            let lines = self.layout.line_metrics();
            ParagraphGeometry {
                size: self.layout.logical_size.map(|extent| extent as f32),
                baselines: [
                    lines.first().map(|line| line[4] as f32),
                    lines.last().map(|line| line[4] as f32),
                ],
                first_line_height: lines.first().map_or(0., |line| line[3] as f32),
            }
        })
    }
    fn hit_test(&self, x: f32, y: f32) -> usize {
        self.layout.hit_test(x as f64, y as f64).unwrap_or(0)
    }
    fn line_range_at(&self, y: f32) -> Option<std::ops::Range<usize>> {
        self.layout.line_range_at(f64::from(y))
    }
    fn caret_rect(&self, byte: usize) -> Option<[f32; 4]> {
        self.layout
            .caret_rect(byte)
            .map(|[x, y, w, h]| [x as f32, y as f32, (x + w) as f32, (y + h) as f32])
    }
    fn selection_rects(&self, range: std::ops::Range<usize>) -> Vec<[f32; 4]> {
        self.layout
            .selection_rects(range)
            .unwrap_or_default()
            .into_iter()
            .map(|[x, y, w, h]| [x as f32, y as f32, (x + w) as f32, (y + h) as f32])
            .collect()
    }
}

impl Cache {
    pub(crate) const ENGINE_NAME: &'static str = "pango-wgpu";

    pub(crate) fn new() -> std::result::Result<Self, ParagraphError> {
        Ok(Self {
            context: LayoutContext::new().map_err(|e| rejected(e.to_string()))?,
            entries: ByteLru::new(512),
            prefetched: lru::LruCache::new(NonZeroUsize::new(16).unwrap()),
            can_prefetch: true,
            asset_error: None,
            generation: 0,
            fonts: Vec::new(),
            stats: ParagraphCacheStats::default(),
            byte_limit: PARAGRAPH_BYTES,
        })
    }
    fn prefetch_next_scale(
        &mut self,
        request: &ParagraphRequest,
        density: f64,
        previous: &GlyphLayout,
    ) {
        if !self.can_prefetch || !request.text.is_ascii() || !request.runs.is_empty() {
            return;
        }
        // The retained text raster watch uses eight density steps per octave.
        let next = density * (1.0_f64 / 8.).exp2();
        let pixels = f64::from(request.font_size) * next;
        if pixels > 512. {
            return;
        }
        let weight = request.font_weight as u16;
        let key = FontsetKey {
            family: request.family.clone(),
            weight,
            italic: request.italic,
            pixels: pixels.to_bits(),
        };
        if self.prefetched.put(key, ()).is_some() {
            return;
        }
        let mut native = TextRequest::new(&request.text);
        native.family = &request.family;
        native.size = f64::from(request.font_size);
        native.weight = weight;
        native.italic = request.italic;
        native.scale = next;
        self.context.prefetch_latin_font(&native, previous);
        self.can_prefetch = false;
    }
    pub(crate) fn layout(
        &mut self,
        request: Arc<ParagraphRequest>,
        scale: f64,
    ) -> std::result::Result<Rc<Paragraph>, ParagraphError> {
        if let Some(error) = &self.asset_error {
            self.stats.misses += 1;
            return Err(rejected(error.clone()));
        }
        let geometry = layout_request(&request);
        let key = (geometry.fingerprint(), scale.to_bits());
        if let Some(p) = self.entries.get(&key)
            && *p.request == geometry
        {
            self.stats.hits += 1;
            return Ok(p.clone());
        }
        self.stats.misses += 1;
        tracing::trace!(
            target: "plico::perf::paragraph",
            text_bytes = request.text.len(),
            font_size = request.font_size,
            wrapping = request.wrap,
            width = request.width,
            scale,
            "native paragraph cache miss"
        );
        if request.max_lines != 0 && request.ellipsis && request.text.contains('\n') {
            return Err(rejected(format!(
                "unsupported paragraph: runs={} spacing={} line_height={:?} max_lines={} ellipsis={} align={:?}",
                request.runs.len(),
                request.letter_spacing,
                request.line_height,
                request.max_lines,
                request.ellipsis,
                request.align
            )));
        }
        let mut native = TextRequest::new(&request.text);
        native.family = &request.family;
        native.size = request.font_size as f64;
        native.weight = request.font_weight as u16;
        native.italic = request.italic;
        native.scale = scale;
        native.width = if request.wrap || request.ellipsis {
            request.width.filter(|v| *v != f32::INFINITY).map(f64::from)
        } else {
            None
        };
        let options = plico_native::text::atlas::LayoutOptions {
            alignment: match request.align {
                plico_renderer::style::TextAlign::Start => {
                    plico_native::text::atlas::Alignment::Start
                }
                plico_renderer::style::TextAlign::Center => {
                    plico_native::text::atlas::Alignment::Center
                }
                plico_renderer::style::TextAlign::End => plico_native::text::atlas::Alignment::End,
                plico_renderer::style::TextAlign::Justify => {
                    plico_native::text::atlas::Alignment::Justify
                }
            },
            ellipsis: request.ellipsis && (!request.wrap || request.max_lines > 0),
            max_lines: request.max_lines,
            letter_spacing: request.letter_spacing as f64,
            line_height: request
                .line_height
                .map(|(v, multiplier)| if multiplier { v * request.font_size } else { v })
                .map(f64::from),
        };
        let spans: Vec<_> = request
            .runs
            .iter()
            .map(|r| {
                if !r.font_weight.is_finite() || !(1. ..=1000.).contains(&r.font_weight) {
                    return Err(rejected("invalid span font weight"));
                }
                Ok(plico_native::text::atlas::LayoutSpan {
                    range: r.range.clone(),
                    size: f64::from(r.font_size),
                    weight: r.font_weight as u16,
                    italic: r.font_italic,
                    line_height: r
                        .line_height
                        .map(|(v, relative)| f64::from(if relative { v * r.font_size } else { v })),
                    color: r.color,
                })
            })
            .collect::<std::result::Result<_, _>>()?;
        let layout = Rc::new(
            self.context
                .layout_rich(&native, options, &spans)
                .map_err(|e| rejected(e.to_string()))?,
        );
        let payload_bytes = std::mem::size_of::<(Paragraph, usize)>()
            + layout.rust_payload_bytes()
            + geometry.text.len()
            + geometry.family.len()
            + geometry.runs.len() * std::mem::size_of::<plico_renderer::text::TextRun>();
        let p = Rc::new(Paragraph {
            request: Arc::new(geometry),
            // Measuring intrinsic widths requires two additional Pango
            // layouts. Keep the laid-out geometry usable without them.
            geometry: OnceCell::new(),
            intrinsic: OnceCell::new(),
            layout,
        });
        if payload_bytes <= self.byte_limit {
            self.stats.evictions +=
                self.entries
                    .put(key, p.clone(), payload_bytes, self.byte_limit);
        }
        Ok(p)
    }

    pub(crate) fn register_font(&mut self, asset: &FontAsset) {
        let context = &mut self.context;
        if let Some(result) = register_font_asset(&mut self.fonts, asset, |bytes, family| {
            context.register_font(bytes, family)
        }) {
            if let Err(error) = result {
                self.asset_error = Some(error.to_string());
            }
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.prefetched.clear();
        self.generation = self.generation.wrapping_add(1);
    }
}
impl Renderer {
    pub(crate) fn paragraph_generation(&self) -> Option<u64> {
        self.native_paragraphs
            .as_ref()
            .map(|cache| cache.borrow().generation)
    }

    /// Inspect paragraph payload separately from the raster atlas and positioned glyphs.
    pub fn paragraph_cache_stats(&self) -> ParagraphCacheStats {
        self.native_paragraphs
            .as_ref()
            .map_or(ParagraphCacheStats::default(), |cache| {
                let cache = cache.borrow();
                let (layouts, rust_payload_bytes) = cache.entries.stats();
                ParagraphCacheStats {
                    layouts,
                    rust_payload_bytes,
                    fonts: cache.fonts.len(),
                    font_bytes: cache.fonts.iter().map(|f| f.bytes().len()).sum(),
                    ..cache.stats
                }
            })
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
        let p = self
            .native_text_cache()?
            .borrow_mut()
            .layout(request, scale)
            .map_err(|source| Error::Paragraph { source })?;
        Ok(p.layout.clone())
    }

    pub(crate) fn prefetch_motion_font(
        &mut self,
        request: &ParagraphRequest,
        density: f64,
        previous: &GlyphLayout,
    ) {
        if let Some(cache) = &self.native_paragraphs {
            cache
                .borrow_mut()
                .prefetch_next_scale(request, density, previous);
        }
    }

    pub(crate) fn begin_font_prefetch(&mut self) {
        if let Some(cache) = &self.native_paragraphs {
            cache.borrow_mut().can_prefetch = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(value: &str) -> Arc<ParagraphRequest> {
        Arc::new(
            ParagraphRequest::from_paint(
                &plico_renderer::style::Paint {
                    text: Some(value.into()),
                    font_size: 16.,
                    ..Default::default()
                },
                None,
            )
            .unwrap(),
        )
    }
    #[test]
    #[ignore = "requires system fonts"]
    fn paragraph_payload_budget_evicts_without_invalidating_live_layouts() {
        let mut cache = Cache::new().unwrap();
        let first = cache.layout(request("AAA"), 1.).unwrap();
        cache.byte_limit = cache.entries.stats().1 * 2;
        cache.layout(request("BBB"), 1.).unwrap();
        cache.layout(request("CCC"), 1.).unwrap();
        assert!(cache.entries.stats().0 <= 2);
        assert!(cache.entries.stats().1 <= cache.byte_limit);
        assert!(cache.stats.evictions > 0);
        assert!(first.caret_rect(1).is_some());
        let hits = cache.stats.hits;
        cache.layout(request("CCC"), 1.).unwrap();
        assert_eq!(cache.stats.hits, hits + 1);
        cache.clear();
        assert_eq!(cache.entries.stats().1, 0);
        assert!(first.caret_rect(1).is_some());
        cache.byte_limit = 1;
        let uncached = cache
            .layout(request("Large uncached paragraph"), 1.)
            .unwrap();
        assert_eq!(cache.entries.stats().0, 0);
        assert_eq!(cache.entries.stats().1, 0);
        assert!(uncached.geometry.get().is_none());
        let geometry = uncached.geometry();
        assert!(geometry.size[0] > 0.);
        assert!(uncached.intrinsic.get().is_none());
        let measured = uncached.metrics();
        assert_eq!(geometry, measured.into());
        assert!(measured.intrinsic[1] >= measured.intrinsic[0]);
        assert_eq!(uncached.intrinsic.get(), Some(&measured.intrinsic));
    }
}
