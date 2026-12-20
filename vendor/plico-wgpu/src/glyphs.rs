//! Bounded native raster fallback for externally shaped glyph runs.
use crate::byte_lru::ByteLru;
use crate::glyph_raster::{
    MAX_RASTER_BYTES, Raster, RasterKey, position_glyphs, raster_origin, translated_bounds,
    unsupported,
};
use crate::{Error, Result};
use kurbo::Rect;
use peniko::ImageData;
use plico_renderer::PaintCommand;
use plico_text::text::positioned::{Font, Glyph, RasterStyle};
use std::{borrow::Cow, num::NonZeroUsize};

type Key<'a> = RasterKey<'a, f64, [f64; 2], Glyph>;

struct MeasuredInk {
    key: Key<'static>,
    bounds: Option<([i32; 2], [u32; 2])>,
}

pub(crate) struct GlyphCache {
    fonts: lru::LruCache<(u64, u32, Vec<i16>), Font>,
    rasters: ByteLru<u64, Raster<Key<'static>>>,
    measured_ink: ByteLru<u64, MeasuredInk>,
    glyph_scratch: Vec<Glyph>,
    font_bytes: usize,
    sources: rustc_hash::FxHashMap<u64, (usize, usize)>,
}
impl Default for GlyphCache {
    fn default() -> Self {
        Self {
            fonts: lru::LruCache::new(NonZeroUsize::new(32).unwrap()),
            rasters: ByteLru::sparse(crate::POSITIONED_GLYPH_RASTERS),
            measured_ink: ByteLru::new(4096),
            glyph_scratch: Vec::new(),
            font_bytes: 0,
            sources: Default::default(),
        }
    }
}
impl GlyphCache {
    // A short pause should not make a visible window pay for every Cairo
    // glyph again. Keep the MRU bitmaps and small native font working sets.
    // Explicit trims and occlusion still discard the entire cache.
    pub(crate) fn trim_visible(&mut self) {
        self.rasters.trim_to_bytes(4 * 1024 * 1024);
        self.measured_ink.clear();
        self.glyph_scratch = Vec::new();
        if self.font_bytes > 1024 * 1024 {
            self.fonts.clear();
            self.sources.clear();
            self.font_bytes = 0;
        }
    }

    #[cfg(feature = "system-text")]
    pub(crate) fn measure_ink(&mut self, command: &PaintCommand) -> Option<Rect> {
        let Some((_, ink)) = self.raster(command, Rect::ZERO).ok()? else {
            return Some(Rect::ZERO);
        };
        // The same extents size the Cairo draw bitmap. Pad for differences in
        // the outward rounding at fractional translation and clip AA.
        Some(ink.inflate(2., 2.))
    }

    pub fn stats(&self) -> (usize, usize, usize, usize) {
        let (rasters, pixel_bytes) = self.rasters.stats();
        (self.fonts.len(), self.font_bytes, rasters, pixel_bytes)
    }

    pub fn raster(
        &mut self,
        command: &PaintCommand,
        clip: Rect,
    ) -> Result<Option<(Option<ImageData>, Rect)>> {
        let PaintCommand::GlyphRun {
            font,
            font_size,
            hint,
            normalized_coords,
            embolden,
            style,
            brush,
            brush_alpha,
            transform,
            glyph_transform,
            glyphs,
            offset,
        } = command
        else {
            return Err(unsupported("expected positioned glyphs"));
        };
        if normalized_coords.len() > 64
            || normalized_coords
                .iter()
                .any(|v| !(-16384..=16384).contains(v))
        {
            return Err(Error::InvalidInput {
                reason:
                    "positioned glyph coordinates require at most 64 normalized axes in [-1, 1]"
                        .into(),
            });
        }
        if glyphs.len() > 100_000 || font.data.len() > 1024 * 1024 * 1024 {
            return Err(Error::InvalidInput {
                reason: format!(
                    "positioned glyph/font resource limit: {} glyphs, {} font bytes",
                    glyphs.len(),
                    font.data.len()
                ),
            });
        }
        if !matches!(style, peniko::Style::Fill(_)) {
            return Err(unsupported("positioned glyph stroke"));
        }
        if !embolden.x.is_finite()
            || !embolden.y.is_finite()
            || embolden.x < 0.
            || embolden.y < 0.
            || embolden.x > f64::from(*font_size) * 2.
            || embolden.y > f64::from(*font_size) * 2.
        {
            return Err(unsupported("invalid positioned glyph emboldening"));
        }
        let peniko::Brush::Solid(color) = brush else {
            return Err(unsupported("non-solid positioned glyph brush"));
        };
        if !brush_alpha.is_finite() || !(0. ..=1.).contains(brush_alpha) {
            return Err(unsupported("invalid glyph brush alpha"));
        }
        let [a, b, c, d, x, y] = transform.as_coeffs();
        let determinant = a * d - b * c;
        if ![a, b, c, d, x, y, determinant]
            .iter()
            .all(|v| v.is_finite())
            || determinant.abs() < 1e-12
        {
            return Err(Error::InvalidInput {
                reason: "positioned glyph run has a nonfinite or singular transform".into(),
            });
        }
        let scale = crate::glyph_transform::glyph_scale(a, b);
        let first = if *embolden == kurbo::Vec2::ZERO {
            glyphs.first()
        } else {
            None
        };
        let shift = raster_origin([a, b, c, d, x, y], first, *offset);
        let mut color = color.components;
        color[3] *= brush_alpha;
        // Reuse the physical-position buffer for lookups, like MyGO's
        // retained painter glyphRun scratch. Only cache inserts own a copy.
        position_glyphs(
            &mut self.glyph_scratch,
            glyphs,
            [a, b, c, d, x, y],
            shift,
            |id, x, y| Glyph { id, x, y },
        );
        let key = Key {
            font: font.data.id(),
            index: font.index,
            size: *font_size as f64 * scale,
            coordinates: Cow::Borrowed(normalized_coords),
            glyph_transform: {
                let [ga, gb, gc, gd, ge, gf] = crate::glyph_transform::normalized_glyph_transform(
                    [a, b, c, d],
                    scale,
                    *glyph_transform,
                );
                [ga, gb, gc, gd, ge * scale, gf * scale]
            },
            embolden: [embolden.x, embolden.y],
            hint: *hint,
            color,
            glyphs: Cow::Borrowed(&self.glyph_scratch),
        };
        let id = key.cache_id(
            key.size.to_bits(),
            key.glyph_transform
                .into_iter()
                .chain(key.embolden)
                .map(f64::to_bits),
            |glyph| (glyph.id, glyph.x.to_bits(), glyph.y.to_bits()),
        );
        if let Some(raster) = self.rasters.get(&id)
            && raster.key == key
        {
            return Ok(Some(raster.clipped_image(shift, clip)));
        }
        if let Some(measured) = self.measured_ink.get(&id)
            && measured.key == key
        {
            let Some((origin, size)) = measured.bounds else {
                return Ok(None);
            };
            let ink = translated_bounds(shift, origin, size);
            if ink.intersect(clip).is_zero_area() {
                return Ok(Some((None, ink)));
            }
        }
        let font_id = (font.data.id(), font.index, normalized_coords.to_vec());
        if !self.fonts.contains(&font_id) {
            let bytes = font.data.len();
            let native = Font::from_shared_variations(
                std::rc::Rc::new(font.data.clone()),
                font.index,
                normalized_coords,
            )
            .map_err(|source| Error::Text { source })?;
            let added = if self.sources.contains_key(&font_id.0) {
                0
            } else {
                bytes
            };
            while self.font_bytes + added > 1024 * 1024 * 1024
                || self.fonts.len() == self.fonts.cap().get()
            {
                let Some(((source, _, _), _)) = self.fonts.pop_lru() else {
                    break;
                };
                let info = self.sources.get_mut(&source).unwrap();
                info.0 -= 1;
                if info.0 == 0 {
                    self.font_bytes -= info.1;
                    self.sources.remove(&source);
                }
            }
            let source = self.sources.entry(font_id.0).or_insert_with(|| {
                self.font_bytes += bytes;
                (0, bytes)
            });
            source.0 += 1;
            self.fonts.put(font_id.clone(), native);
        }
        let mut clipped = None;
        let Some(bitmap) = self
            .fonts
            .get(&font_id)
            .unwrap()
            .raster_if(
                &key.glyphs,
                RasterStyle {
                    size: key.size,
                    hint: key.hint,
                    color: key.color,
                    matrix: key.glyph_transform,
                    embolden: key.embolden,
                },
                |origin, size| {
                    let ink = translated_bounds(shift, origin, size);
                    if ink.intersect(clip).is_zero_area() {
                        clipped = Some((origin, size));
                        return false;
                    }
                    true
                },
            )
            .map_err(|source| Error::Text { source })?
        else {
            let result =
                clipped.map(|(origin, size)| (None, translated_bounds(shift, origin, size)));
            if clip.is_zero_area() {
                let bytes = std::mem::size_of::<MeasuredInk>()
                    + std::mem::size_of_val(key.glyphs.as_ref())
                    + std::mem::size_of_val(key.coordinates.as_ref());
                self.measured_ink.put(
                    id,
                    MeasuredInk {
                        key: key.into_owned(),
                        bounds: clipped,
                    },
                    bytes,
                    4 * 1024 * 1024,
                );
            }
            return Ok(result);
        };
        let bytes = bitmap.rgba.len()
            + std::mem::size_of_val(key.glyphs.as_ref())
            + std::mem::size_of_val(key.coordinates.as_ref());
        let rect = translated_bounds(shift, bitmap.origin, bitmap.size);
        let raster = Raster::new(key.into_owned(), bitmap.origin, bitmap.size, bitmap.rgba);
        let image = raster.image.clone();
        self.rasters.put(id, raster, bytes, MAX_RASTER_BYTES);
        Ok(Some((Some(image), rect)))
    }
}
