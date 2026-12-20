//! Bounded Swash raster fallback for externally shaped glyph runs.
//!
//! Parley already selected the exact font, glyph IDs and positions. Native
//! paragraph APIs cannot reconstruct that run without reshaping it, so the
//! non-Linux backends raster the retained run directly from its font
//! bytes. This is also independent of fonts installed on the host machine.

use crate::byte_lru::ByteLru;
use crate::glyph_raster::{
    MAX_RASTER_BYTES, Raster, RasterKey, position_glyphs, raster_origin, translated_bounds,
    unsupported,
};
use crate::{Error, Result};
use kurbo::Rect;
use peniko::ImageData;
use plico_renderer::{Glyph, PaintCommand};
use std::borrow::Cow;
use swash::{
    FontRef,
    scale::{Render, ScaleContext, Source, StrikeWith, image::Content},
    zeno::{Format, Transform, Vector},
};

#[cfg(any(
    test,
    all(
        feature = "system-text",
        any(target_os = "macos", target_os = "windows")
    ),
    all(feature = "web", target_arch = "wasm32"),
))]
#[path = "portable_glyphs/ink.rs"]
mod ink;
#[cfg(test)]
#[path = "portable_glyphs/tests.rs"]
mod tests;

type Key<'a> = RasterKey<'a, f32, f32, Glyph>;

pub(crate) struct GlyphCache {
    context: ScaleContext,
    rasters: ByteLru<u64, Raster<Key<'static>>>,
    glyph_scratch: Vec<Glyph>,
    #[cfg(any(
        test,
        all(
            feature = "system-text",
            any(target_os = "macos", target_os = "windows")
        ),
        all(feature = "web", target_arch = "wasm32"),
    ))]
    ink: ink::InkCache,
}

impl Default for GlyphCache {
    fn default() -> Self {
        Self {
            context: ScaleContext::new(),
            rasters: ByteLru::sparse(crate::POSITIONED_GLYPH_RASTERS),
            glyph_scratch: Vec::new(),
            #[cfg(any(
                test,
                all(
                    feature = "system-text",
                    any(target_os = "macos", target_os = "windows")
                ),
                all(feature = "web", target_arch = "wasm32"),
            ))]
            ink: ink::InkCache::default(),
        }
    }
}

fn byte(value: f32) -> u8 {
    (value.clamp(0., 1.) * 255.).round() as u8
}

fn over(dst: &mut [u8], src: [u8; 4]) {
    let inverse = 255_u16 - u16::from(src[3]);
    for channel in 0..3 {
        dst[channel] = (u16::from(src[channel]) + (u16::from(dst[channel]) * inverse + 127) / 255)
            .min(255) as u8;
    }
    dst[3] = (u16::from(src[3]) + (u16::from(dst[3]) * inverse + 127) / 255).min(255) as u8;
}

impl GlyphCache {
    #[cfg(any(
        test,
        all(
            feature = "system-text",
            any(target_os = "macos", target_os = "windows")
        ),
        all(feature = "web", target_arch = "wasm32"),
    ))]
    pub(crate) fn measure_ink(&mut self, command: &PaintCommand) -> Option<Rect> {
        self.ink.measure(&mut self.context, command)
    }

    pub fn stats(&self) -> (usize, usize, usize, usize) {
        let (rasters, pixel_bytes) = self.rasters.stats();
        (0, 0, rasters, pixel_bytes)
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
        if glyphs.is_empty() {
            return Ok(None);
        }
        if glyphs.len() > 100_000
            || font.data.len() > 1024 * 1024 * 1024
            || normalized_coords.len() > 64
            || glyphs.iter().any(|glyph| {
                glyph.id > u32::from(u16::MAX) || !glyph.x.is_finite() || !glyph.y.is_finite()
            })
        {
            return Err(Error::InvalidInput {
                reason: "positioned glyph resource limit exceeded".into(),
            });
        }
        if !matches!(style, peniko::Style::Fill(_)) {
            return Err(unsupported("positioned glyph stroke"));
        }
        let peniko::Brush::Solid(color) = brush else {
            return Err(unsupported("non-solid positioned glyph brush"));
        };
        let [a, b, c, d, x, y] = transform.as_coeffs();
        let scale = crate::glyph_transform::glyph_scale(a, b);
        if ![a, b, c, d, x, y, scale, *brush_alpha as f64]
            .iter()
            .all(|value| value.is_finite())
            || scale <= f64::EPSILON
            || !(0. ..=1.).contains(brush_alpha)
            || !font_size.is_finite()
            || *font_size <= 0.
            || !embolden.x.is_finite()
            || !embolden.y.is_finite()
            || embolden.x < 0.
            || embolden.y < 0.
            || color.components.iter().any(|value| !value.is_finite())
        {
            return Err(Error::InvalidInput {
                reason: "invalid positioned glyph transform or alpha".into(),
            });
        }
        let shift = raster_origin([a, b, c, d, x, y], glyphs.first(), *offset);
        let [ra, rb, rc, rd, re, rf] = crate::glyph_transform::normalized_glyph_transform(
            [a, b, c, d],
            scale,
            *glyph_transform,
        );
        let mut color = color.components;
        color[3] *= brush_alpha;
        position_glyphs(
            &mut self.glyph_scratch,
            glyphs,
            [a, b, c, d, x, y],
            shift,
            |id, x, y| Glyph {
                id,
                x: x as f32,
                y: y as f32,
            },
        );
        let key = Key {
            font: font.data.id(),
            index: font.index,
            size: *font_size * scale as f32,
            coordinates: Cow::Borrowed(normalized_coords),
            glyph_transform: [
                ra as f32, rb as f32, rc as f32, rd as f32, re as f32, rf as f32,
            ],
            embolden: ((embolden.x + embolden.y) * 0.5 * scale) as f32,
            hint: *hint,
            color,
            glyphs: Cow::Borrowed(&self.glyph_scratch),
        };
        let id = key.cache_id(
            key.size.to_bits(),
            key.glyph_transform
                .into_iter()
                .chain([key.embolden])
                .map(f32::to_bits),
            |glyph| (glyph.id, glyph.x.to_bits(), glyph.y.to_bits()),
        );
        if let Some(raster) = self.rasters.get(&id)
            && raster.key == key
        {
            return Ok(Some(raster.clipped_image(shift, clip)));
        }

        let font_ref = FontRef::from_index(font.data.as_ref(), font.index as usize)
            .ok_or_else(|| unsupported("invalid positioned glyph font"))?;
        let mut scaler = self
            .context
            .builder(font_ref)
            .size(key.size)
            .hint(key.hint)
            .normalized_coords(key.coordinates.iter().copied())
            .build();
        let transform = Transform::new(
            key.glyph_transform[0],
            key.glyph_transform[1],
            key.glyph_transform[2],
            key.glyph_transform[3],
            key.glyph_transform[4],
            key.glyph_transform[5],
        );
        let sources = [
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ];
        let mut rendered = Vec::with_capacity(key.glyphs.len());
        let mut bounds_i = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
        for glyph in key.glyphs.iter() {
            let base_x = glyph.x.floor() as i32;
            let base_y = glyph.y.floor() as i32;
            let mut render = Render::new(&sources);
            render
                .format(Format::Alpha)
                .offset(Vector::new(glyph.x.fract(), glyph.y.fract()))
                .transform(Some(transform))
                .embolden(key.embolden.max(0.));
            let Some(image) = render.render(&mut scaler, glyph.id as u16) else {
                continue;
            };
            let left = base_x + image.placement.left;
            let top = base_y - image.placement.top;
            let right = left + image.placement.width as i32;
            let bottom = top + image.placement.height as i32;
            bounds_i[0] = bounds_i[0].min(left);
            bounds_i[1] = bounds_i[1].min(top);
            bounds_i[2] = bounds_i[2].max(right);
            bounds_i[3] = bounds_i[3].max(bottom);
            rendered.push((image, left, top));
        }
        if rendered.is_empty() || bounds_i[2] <= bounds_i[0] || bounds_i[3] <= bounds_i[1] {
            return Ok(None);
        }
        let width = (bounds_i[2] - bounds_i[0]) as u32;
        let height = (bounds_i[3] - bounds_i[1]) as u32;
        let bytes = width as usize * height as usize * 4;
        if width > 16_384 || height > 16_384 || bytes > MAX_RASTER_BYTES {
            return Err(Error::InvalidInput {
                reason: "positioned glyph raster exceeds 64 MiB".into(),
            });
        }
        let origin = [bounds_i[0], bounds_i[1]];
        let ink = translated_bounds(shift, origin, [width, height]);
        if ink.intersect(clip).is_zero_area() {
            return Ok(Some((None, ink)));
        }
        let mut rgba = vec![0_u8; bytes];
        for (image, left, top) in rendered {
            for row in 0..image.placement.height as usize {
                for column in 0..image.placement.width as usize {
                    let source_index = row * image.placement.width as usize + column;
                    let source = match image.content {
                        Content::Mask => {
                            let alpha = f32::from(image.data[source_index]) / 255. * key.color[3];
                            let alpha_byte = byte(alpha);
                            [
                                byte(key.color[0] * alpha),
                                byte(key.color[1] * alpha),
                                byte(key.color[2] * alpha),
                                alpha_byte,
                            ]
                        }
                        Content::Color => {
                            let source_index = source_index * 4;
                            let alpha =
                                f32::from(image.data[source_index + 3]) / 255. * key.color[3];
                            [
                                byte(f32::from(image.data[source_index]) / 255. * alpha),
                                byte(f32::from(image.data[source_index + 1]) / 255. * alpha),
                                byte(f32::from(image.data[source_index + 2]) / 255. * alpha),
                                byte(alpha),
                            ]
                        }
                        Content::SubpixelMask => continue,
                    };
                    let x = (left - bounds_i[0]) as usize + column;
                    let y = (top - bounds_i[1]) as usize + row;
                    over(&mut rgba[(y * width as usize + x) * 4..][..4], source);
                }
            }
        }
        let raster = Raster::new(key.into_owned(), origin, [width, height], rgba);
        let image = raster.image.clone();
        self.rasters.put(id, raster, bytes, MAX_RASTER_BYTES);
        Ok(Some((Some(image), ink)))
    }
}
