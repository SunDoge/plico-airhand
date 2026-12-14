use kurbo::{Affine, Rect, Vec2};
use lru::LruCache;
use plico_renderer::PaintCommand;
use std::{num::NonZeroUsize, sync::Arc};
use swash::{
    FontRef,
    scale::{ScaleContext, Scaler, StrikeWith},
    zeno::Transform,
};

#[derive(PartialEq, Eq, Hash)]
struct FontKey {
    blob: u64,
    index: u32,
    size: u32,
    hint: bool,
    coords: Arc<[i16]>,
    transform: [u64; 6],
}

pub(super) struct InkCache(LruCache<FontKey, LruCache<u16, Rect>>);

impl Default for InkCache {
    fn default() -> Self {
        Self(LruCache::new(NonZeroUsize::new(32).unwrap()))
    }
}

impl InkCache {
    pub(super) fn measure(
        &mut self,
        context: &mut ScaleContext,
        command: &PaintCommand,
    ) -> Option<Rect> {
        let PaintCommand::GlyphRun {
            font,
            font_size,
            normalized_coords,
            hint,
            transform,
            glyph_transform,
            embolden,
            glyphs,
            ..
        } = command
        else {
            return None;
        };
        // Window scenes are recorded at the physical raster scale. Leave other
        // transforms and synthetic weight to the normal raster path.
        if *transform != Affine::IDENTITY
            || *embolden != Vec2::ZERO
            || !font_size.is_finite()
            || *font_size <= 0.
            || glyphs
                .iter()
                .any(|g| g.id > u16::MAX.into() || !g.x.is_finite() || !g.y.is_finite())
        {
            return None;
        }
        let matrix = glyph_transform.unwrap_or(Affine::IDENTITY).as_coeffs();
        let key = FontKey {
            blob: font.data.id(),
            index: font.index,
            size: font_size.to_bits(),
            hint: *hint,
            coords: normalized_coords.clone(),
            transform: matrix.map(f64::to_bits),
        };
        let cache = self
            .0
            .get_or_insert_mut(key, || LruCache::sparse(NonZeroUsize::new(4096).unwrap()));
        let mut scaler = if glyphs.iter().all(|g| cache.contains(&(g.id as u16))) {
            None
        } else {
            let source = FontRef::from_index(font.data.as_ref(), font.index as usize)?;
            Some(
                context
                    .builder(source)
                    .size(*font_size)
                    .hint(*hint)
                    .normalized_coords(normalized_coords.iter().copied())
                    .build(),
            )
        };
        let [a, b, c, d, x, y] = matrix.map(|value| value as f32);
        let outline_transform = Transform::new(a, b, c, d, x, y);
        let mut run: Option<Rect> = None;
        for glyph in glyphs.iter() {
            let id = glyph.id as u16;
            let ink = if let Some(ink) = cache.get(&id) {
                *ink
            } else {
                let ink = glyph_ink(scaler.as_mut()?, id, &outline_transform);
                cache.put(id, ink);
                ink
            };
            if !ink.is_zero_area() {
                let positioned = ink + Vec2::new(glyph.x.into(), glyph.y.into());
                run = Some(run.map_or(positioned, |prev| prev.union(positioned)));
            }
        }
        // The positions above are unrounded baselines. Swash passes fractional
        // phase to both the mask placement and the mask rendering offset. Leave
        // room for both offsets, pixel rounding and the clip's AA edge.
        Some(run.map_or(Rect::ZERO, |ink| ink.inflate(4., 4.)))
    }
}

fn glyph_ink(scaler: &mut Scaler<'_>, id: u16, transform: &Transform) -> Rect {
    // Match portable_glyphs::raster source priority. Color bitmap strikes use
    // their own placement and bypass the outline transform in Swash Render.
    let color = scaler.scale_color_outline(id);
    if color.is_none()
        && let Some(image) = scaler.scale_color_bitmap(id, StrikeWith::BestFit)
    {
        let placement = image.placement;
        let x = f64::from(placement.left);
        let y = -f64::from(placement.top);
        return Rect::new(
            x,
            y,
            x + f64::from(placement.width),
            y + f64::from(placement.height),
        );
    }
    let Some(mut outline) = color.or_else(|| scaler.scale_outline(id)) else {
        return Rect::ZERO;
    };
    outline.transform(transform);
    let bounds = outline.bounds();
    Rect::new(
        bounds.min.x.into(),
        -f64::from(bounds.max.y),
        bounds.max.x.into(),
        -f64::from(bounds.min.y),
    )
}
