use crate::{
    Draw, Quad, QuadGeometry,
    image::{CoveragePath, CoverageTint, ImageQuad},
    scene::{PreparedLayer, path_gradient::PathGradient},
};
use peniko::{Extend, ImageAlphaType, ImageFormat, ImageQuality};
use rustc_hash::FxHasher;
use std::hash::{Hash, Hasher};

#[derive(Default, PartialEq)]
pub(super) struct Content {
    pub(super) hash: u64,
    size: [f32; 2],
    draws: Vec<LocalDraw>,
    gradients: Vec<PathGradient>,
    // All text runs in the tile share this buffer.
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    glyphs: Vec<LocalGlyph>,
}

#[derive(PartialEq)]
enum LocalDraw {
    Quad(LocalQuad),
    PositionedGlyph(LocalQuad),
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    Text(LocalText),
}

#[derive(PartialEq)]
struct LocalQuad {
    quad: Quad,
    // The vertex shader adds its AA fringe in world space before subtracting
    // frame.origin. Require the projected edges to agree, including rounding.
    edges: [f32; 4],
    raster: Option<LocalRaster>,
}

#[derive(PartialEq)]
enum LocalRaster {
    Image(LocalImage),
    Coverage(LocalCoverage),
}

#[derive(PartialEq)]
struct LocalCoverage {
    id: u64,
    size: [u32; 2],
    transparent_center: Option<[u32; 4]>,
    tint: LocalTint,
    grayscale: bool,
}

#[derive(PartialEq)]
enum LocalTint {
    Path([u8; 4]),
    Image([f32; 4]),
    Gradient(usize),
}

#[derive(PartialEq)]
struct LocalImage {
    id: u64,
    size: [u32; 2],
    format: ImageFormat,
    alpha_type: ImageAlphaType,
    uv: [f32; 4],
    quality: ImageQuality,
    grayscale: bool,
    extend: [Extend; 2],
    alpha: f32,
}

#[cfg(all(target_os = "linux", feature = "system-text"))]
#[derive(PartialEq)]
struct LocalText {
    layout: u64,
    glyphs: std::ops::Range<usize>,
    color: [f32; 4],
    clip: Option<[f32; 4]>,
    clip_radii: [f32; 4],
    clip_antialias: bool,
}

#[cfg(all(target_os = "linux", feature = "system-text"))]
#[derive(Hash, PartialEq)]
struct LocalGlyph {
    origin: [i16; 2],
    phase: u8,
}

#[cfg(all(target_os = "linux", feature = "system-text"))]
impl LocalText {
    fn new(
        run: crate::text::TextRun<'_>,
        origin: [f32; 2],
        size: [f32; 2],
        local_glyphs: &mut Vec<LocalGlyph>,
    ) -> Option<Self> {
        let clip = run.clip?;
        let glyphs = run.layout.glyphs();
        if glyphs.len() > 64
            || run.clip_contour.is_some()
            || run.scale != 1.
            || run.vertical_ratio != 1.
            || run.continuous
            || run.unhinted
            || run.text_offset != [0.; 2]
            || !clip.into_iter().all(bounded)
        {
            return None;
        }
        let [ox, oy] = origin.map(f64::from);
        let start = local_glyphs.len();
        local_glyphs.reserve(glyphs.len());
        for glyph in glyphs {
            let x = glyph.x + run.origin[0];
            let y = glyph.y + run.origin[1];
            if ![x, y].into_iter().all(|v| v.abs() <= 8192.) {
                return None;
            }
            let (x, phase) = crate::text_phase::horizontal(x, 0.);
            let y = crate::text_phase::vertical(y, 0.);
            local_glyphs.push(LocalGlyph {
                origin: [(x - ox) as i16, (y - oy) as i16],
                phase,
            });
        }
        let clip = relative_clip(clip, origin, size, run.clip_radii);
        Some(Self {
            layout: run.layout.raster_id(),
            glyphs: start..local_glyphs.len(),
            color: run.color,
            clip,
            clip_radii: run.clip_radii,
            clip_antialias: clip.is_some() && run.clip_antialias,
        })
    }
}

impl Content {
    pub(super) fn update(&mut self, layer: &PreparedLayer) -> Option<()> {
        self.draws.clear();
        self.gradients.clear();
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        self.glyphs.clear();
        let [x, y, w, h] = layer.quad.rect;
        let source = layer.scene.draw_iter();
        if source.len() == 0
            || source.len() > 8
            || ![x, y].iter().all(|v| bounded(*v) && v.fract() == 0.)
        {
            return None;
        }
        let size = [w, h];
        let mut hash = FxHasher::default();
        size.map(f32::to_bits).hash(&mut hash);
        self.draws.reserve_exact(source.len());
        let origin = [x, y];
        for item in source {
            let draw = match item {
                Draw::Quad(quad) => LocalDraw::Quad(LocalQuad::new(*quad, None, origin, size)?),
                Draw::Image(image) => LocalDraw::Quad(LocalQuad::new(
                    image.quad,
                    Some(LocalRaster::Image(LocalImage::new(image)?)),
                    origin,
                    size,
                )?),
                Draw::PositionedGlyph(crate::image::PositionedGlyph(image)) => {
                    LocalDraw::PositionedGlyph(LocalQuad::positioned_glyph(image, origin, size)?)
                }
                Draw::CoveragePath(path) => LocalDraw::Quad(LocalQuad::coverage(
                    path,
                    origin,
                    size,
                    &mut self.gradients,
                )?),
                #[cfg(all(target_os = "linux", feature = "system-text"))]
                Draw::Text(text) => {
                    LocalDraw::Text(LocalText::new(text, origin, size, &mut self.glyphs)?)
                }
                _ => return None,
            };
            self.hash_draw(&draw, &mut hash);
            self.draws.push(draw);
        }
        self.hash = hash.finish();
        self.size = size;
        Some(())
    }

    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.scratch_bytes()
    }

    pub(super) fn scratch_bytes(&self) -> usize {
        let bytes = self.draws.capacity() * std::mem::size_of::<LocalDraw>()
            + self.gradients.capacity() * std::mem::size_of::<PathGradient>();
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        let bytes = bytes + self.glyphs.capacity() * std::mem::size_of::<LocalGlyph>();
        bytes
    }

    fn hash_draw(&self, draw: &LocalDraw, hash: &mut FxHasher) {
        std::mem::discriminant(draw).hash(hash);
        match draw {
            LocalDraw::Quad(draw) | LocalDraw::PositionedGlyph(draw) => {
                draw.edges.map(f32::to_bits).hash(hash);
                draw.quad
                    .colors
                    .map(|rgba| rgba.map(f32::to_bits))
                    .hash(hash);
                draw.quad.border_color.map(f32::to_bits).hash(hash);
                draw.quad.border_width.to_bits().hash(hash);
                match &draw.raster {
                    None => (),
                    Some(LocalRaster::Image(image)) => image.id.hash(hash),
                    Some(LocalRaster::Coverage(mask)) => {
                        mask.id.hash(hash);
                        std::mem::discriminant(&mask.tint).hash(hash);
                        match mask.tint {
                            LocalTint::Path(color) => color.hash(hash),
                            LocalTint::Image(color) => color.map(f32::to_bits).hash(hash),
                            LocalTint::Gradient(index) => {
                                let gradient = &self.gradients[index];
                                gradient
                                    .colors
                                    .map(|rgba| rgba.map(f32::to_bits))
                                    .hash(hash);
                                gradient.parameters.map(f32::to_bits).hash(hash);
                                gradient.stops.map(f32::to_bits).hash(hash);
                                gradient.mode.to_bits().hash(hash);
                            }
                        }
                    }
                }
            }
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            LocalDraw::Text(text) => {
                text.layout.hash(hash);
                self.glyphs[text.glyphs.clone()].first().hash(hash);
                text.color.map(f32::to_bits).hash(hash);
            }
        }
    }
}

fn bounded(value: f32) -> bool {
    value.abs() <= 16384.
}

fn relative_clip(
    [cx, cy, w, h]: [f32; 4],
    [ox, oy]: [f32; 2],
    [tw, th]: [f32; 2],
    radii: [f32; 4],
) -> Option<[f32; 4]> {
    let [left, top] = [cx - ox, cy - oy];
    // A rectangular clip enclosing the tile covers all its pixel centers.
    (radii != [0.; 4] || left > 0. || top > 0. || left + w < tw || top + h < th)
        .then_some([left, top, w, h])
}

impl LocalQuad {
    fn positioned_glyph(image: &ImageQuad, origin: [f32; 2], size: [f32; 2]) -> Option<Self> {
        let [x, y, w, h] = image.quad.rect;
        // The packed glyph path has no analytic edge coverage. Its separate
        // image fallback matches when the same unmodified texels cover whole
        // device pixels and both paths use the same rectangular clip.
        if x.fract() != 0.
            || y.fract() != 0.
            || [w, h] != [image.image.width as f32, image.image.height as f32]
            || image.uv != [0., 0., 1., 1.]
            || image.quality != ImageQuality::Low
            || image.extend != [Extend::Pad; 2]
            || image.grayscale
            || image.quad.radii != [0.; 4]
            || image.quad.clip_radii != [0.; 4]
        {
            return None;
        }
        // All coordinates are bounded integers, so comparing the padded
        // fallback edges also proves equality of the unpadded glyph edges.
        Self::new(
            image.quad,
            Some(LocalRaster::Image(LocalImage::new(image)?)),
            origin,
            size,
        )
    }

    fn coverage(
        path: &CoveragePath,
        origin: [f32; 2],
        size: [f32; 2],
        gradients: &mut Vec<PathGradient>,
    ) -> Option<Self> {
        let image = &path.image;
        let [x, y, w, h] = path.quad.rect;
        // Packed and standalone masks sample the same texel centers here.
        if x.fract() != 0. || y.fract() != 0. || [w, h] != [image.width as f32, image.height as f32]
        {
            return None;
        }
        let tint = match &path.tint {
            CoverageTint::Path(color) => LocalTint::Path(*color),
            CoverageTint::Image(color) => LocalTint::Image(*color),
            CoverageTint::Gradient(gradient) => {
                // The shader's gradient parameters are relative to its mask.
                let index = gradients.len();
                gradients.push(**gradient);
                LocalTint::Gradient(index)
            }
        };
        let raster = LocalRaster::Coverage(LocalCoverage {
            id: image.data.id(),
            size: [image.width, image.height],
            transparent_center: image.transparent_center,
            tint,
            grayscale: path.grayscale,
        });
        Self::new(path.quad, Some(raster), origin, size)
    }

    fn new(
        mut quad: Quad,
        raster: Option<LocalRaster>,
        origin: [f32; 2],
        size: [f32; 2],
    ) -> Option<Self> {
        let [x, y, w, h] = quad.rect;
        if !matches!(quad.geometry, QuadGeometry::AxisAligned)
            || quad.clip_contour.is_some()
            || quad.material
            || quad.shadow_sigma != 0.
            || quad.shadow_smoothing != 0.
            || quad.shadow_hole.is_some()
            || !quad.rect.into_iter().all(bounded)
        {
            return None;
        }
        let [ox, oy] = origin;
        let edges = [
            (x - 1.) - ox,
            (y - 1.) - oy,
            (x + ((w + 2.) - 1.)) - ox,
            (y + ((h + 2.) - 1.)) - oy,
        ];
        let [cx, cy, cw, ch] = quad.clip?;
        if ![cx, cy, cw, ch].into_iter().all(bounded) {
            return None;
        }
        quad.clip = relative_clip([cx, cy, cw, ch], origin, size, quad.clip_radii);
        if quad.clip.is_none() {
            quad.clip_antialias = false;
        }
        quad.rect = [x - ox, y - oy, w, h];
        Some(Self {
            quad,
            edges,
            raster,
        })
    }
}

impl LocalImage {
    fn new(image: &ImageQuad) -> Option<Self> {
        if image.uv_transform.is_some() || image.tint.is_some() {
            return None;
        }
        let data = &image.image;
        Some(Self {
            id: data.data.id(),
            size: [data.width, data.height],
            format: data.format,
            alpha_type: data.alpha_type,
            uv: image.uv,
            quality: image.quality,
            grayscale: image.grayscale,
            extend: image.extend,
            alpha: image.alpha,
        })
    }
}
