//! Cache records for already-shaped glyph runs, shared by outline rasterizers.

use crate::{Error, image::premultiplied_rgba};
use kurbo::Rect;
use peniko::ImageData;
use std::{
    borrow::Cow,
    hash::{Hash, Hasher},
};

pub(crate) const MAX_RASTER_BYTES: usize = 64 * 1024 * 1024;

#[derive(PartialEq)]
pub(crate) struct RasterKey<'a, Scale, Embolden, Glyph: Clone> {
    pub font: u64,
    pub index: u32,
    pub size: Scale,
    pub coordinates: Cow<'a, [i16]>,
    pub glyph_transform: [Scale; 6],
    pub embolden: Embolden,
    pub hint: bool,
    pub color: [f32; 4],
    pub glyphs: Cow<'a, [Glyph]>,
}

impl<Scale, Embolden, Glyph: Clone> RasterKey<'_, Scale, Embolden, Glyph> {
    pub fn into_owned(self) -> RasterKey<'static, Scale, Embolden, Glyph>
    where
        Glyph: 'static,
    {
        RasterKey {
            coordinates: Cow::Owned(self.coordinates.into_owned()),
            glyphs: Cow::Owned(self.glyphs.into_owned()),
            ..self
        }
    }

    pub fn cache_id<Bits: Hash>(
        &self,
        size: Bits,
        geometry: impl IntoIterator<Item = Bits>,
        position: impl Fn(&Glyph) -> (u32, Bits, Bits),
    ) -> u64 {
        let mut hash = rustc_hash::FxHasher::default();
        self.font.hash(&mut hash);
        self.index.hash(&mut hash);
        size.hash(&mut hash);
        self.hint.hash(&mut hash);
        self.coordinates.hash(&mut hash);
        for value in geometry {
            value.hash(&mut hash);
        }
        for value in self.color {
            value.to_bits().hash(&mut hash);
        }
        for glyph in self.glyphs.iter() {
            position(glyph).hash(&mut hash);
        }
        hash.finish()
    }
}

pub(crate) struct Raster<Key> {
    pub key: Key,
    pub image: ImageData,
    origin: [i32; 2],
}

impl<Key> Raster<Key> {
    pub fn new(key: Key, origin: [i32; 2], size: [u32; 2], rgba: Vec<u8>) -> Self {
        Self {
            key,
            origin,
            image: premultiplied_rgba(size, rgba),
        }
    }

    pub fn clipped_image(&self, shift: [f64; 2], clip: Rect) -> (Option<ImageData>, Rect) {
        let ink = translated_bounds(shift, self.origin, [self.image.width, self.image.height]);
        let image = (!ink.intersect(clip).is_zero_area()).then(|| self.image.clone());
        (image, ink)
    }
}

/// Anchor the raster on whole pixels at rest, leaving the animation's
/// fractional translation to the sampler instead of the font rasterizer.
pub(crate) fn raster_origin(
    [a, b, c, d, x, y]: [f64; 6],
    first: Option<&plico_renderer::Glyph>,
    [dx, dy]: [f64; 2],
) -> [f64; 2] {
    let (x, y) = (x - dx, y - dy);
    let [left, top] = if let Some(first) = first {
        let [gx, gy] = [f64::from(first.x), f64::from(first.y)];
        [(a * gx + c * gy + x).floor(), (b * gx + d * gy + y).floor()]
    } else {
        [x.floor(), y.floor()]
    };
    [left + dx, top + dy]
}

pub(crate) fn position_glyphs<G>(
    scratch: &mut Vec<G>,
    glyphs: &[plico_renderer::Glyph],
    [a, b, c, d, x, y]: [f64; 6],
    shift: [f64; 2],
    make: impl Fn(u32, f64, f64) -> G,
) {
    scratch.clear();
    scratch.extend(glyphs.iter().map(|glyph| {
        make(
            glyph.id,
            a * f64::from(glyph.x) + c * f64::from(glyph.y) + (x - shift[0]),
            b * f64::from(glyph.x) + d * f64::from(glyph.y) + (y - shift[1]),
        )
    }));
}

pub(crate) fn translated_bounds(
    shift: [f64; 2],
    [x, y]: [i32; 2],
    [width, height]: [u32; 2],
) -> Rect {
    let left = shift[0] + f64::from(x);
    let top = shift[1] + f64::from(y);
    Rect::new(left, top, left + f64::from(width), top + f64::from(height))
}

pub(crate) fn unsupported(reason: &str) -> Error {
    Error::Unsupported {
        command: 0,
        reason: reason.into(),
    }
}
