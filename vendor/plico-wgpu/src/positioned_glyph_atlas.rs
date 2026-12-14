//! Append new glyph rasters to a page without moving existing placements.

use crate::atlas_shelves::AtlasShelves;
use crate::atlas_uploads::AtlasUploads;
use crate::image::GpuImage;
use peniko::ImageData;
use rustc_hash::FxHashMap;
use std::rc::Rc;

const WIDTH: u32 = 512;
pub(crate) const INITIAL_HEIGHT: u32 = 64;
const MAX_HEIGHT: u32 = 2048;
const PITCH: usize = WIDTH as usize * 4;

pub(crate) struct PositionedGlyphAtlas {
    texture: wgpu::Texture,
    height: u32,
    pub(crate) binding: Rc<GpuImage>,
    slots: FxHashMap<(u64, u32, u32), Placement>,
    shelves: AtlasShelves,
    pixels: Vec<u8>,
    uploads: AtlasUploads,
    full: bool,
    frame: u64,
    used: usize,
}

struct Placement {
    uv: [f32; 4],
    used: u64,
}

impl PositionedGlyphAtlas {
    pub(crate) fn bytes(&self) -> usize {
        PITCH * self.height as usize
    }

    pub(crate) fn supported(texture_limit: u32) -> bool {
        texture_limit >= WIDTH
    }

    pub(crate) fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout, height: u32) -> Self {
        let texture = crate::texture::create_2d(
            device,
            Some("Plico positioned glyph atlas"),
            crate::texture::extent_2d([WIDTH, height]),
            1,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let binding = GpuImage::from_layer(device, layout, &texture);
        Self {
            texture,
            height,
            binding,
            slots: FxHashMap::default(),
            shelves: AtlasShelves::default(),
            pixels: Vec::new(),
            uploads: AtlasUploads::default(),
            full: false,
            frame: 0,
            used: 0,
        }
    }

    /// Keep the page when most of its glyphs are still in use. Continually
    /// repacking an overflowing view would reupload its whole working set.
    pub(crate) fn begin_frame(&mut self, texture_limit: u32) -> Option<u32> {
        if self.full {
            if self.used * 3 <= self.slots.len() * 2 {
                // An empty page filled by a single oversized tile still has
                // to grow before it can fit any of those tiles.
                if !self.slots.is_empty() {
                    return Some(self.height);
                }
            }
            if self.height * 2 <= texture_limit.min(MAX_HEIGHT) {
                return Some(self.height * 2);
            }
        }
        self.frame = self.frame.wrapping_add(1);
        self.used = 0;
        None
    }

    pub(crate) fn place(&mut self, image: &ImageData) -> Option<[f32; 4]> {
        let key = (image.data.id(), image.width, image.height);
        if let Some(tile) = self.slots.get_mut(&key) {
            self.used += usize::from(tile.used != self.frame);
            tile.used = self.frame;
            return Some(tile.uv);
        }
        // The positioned glyph pipeline samples only texel centers inside an
        // integer-pixel quad. Even touching glyphs never sample one another.
        let [width, height] = [image.width, image.height];
        let Some([x, y]) = self.shelves.place(
            [width, height],
            [WIDTH, self.height],
            self.height - self.shelves.reserved,
            false,
        ) else {
            self.full = true;
            return None;
        };
        let needed = (y + height) as usize * PITCH;
        if needed > self.pixels.len() {
            self.pixels.resize(needed.next_power_of_two(), 0);
        }
        let offset = y as usize * PITCH + x as usize * 4;
        let stride = width as usize * 4;
        let source = image.data.data();
        for row in 0..height as usize {
            let target = offset + row * PITCH;
            self.pixels[target..target + stride].copy_from_slice(&source[row * stride..][..stride]);
        }
        let tile = [
            x as f32 / WIDTH as f32,
            y as f32 / self.height as f32,
            width as f32 / WIDTH as f32,
            height as f32 / self.height as f32,
        ];
        self.uploads.push([x, y, x + width, y + height]);
        self.slots.insert(
            key,
            Placement {
                uv: tile,
                used: self.frame,
            },
        );
        self.used += 1;
        Some(tile)
    }

    pub(crate) fn upload(&mut self, queue: &wgpu::Queue) -> (u64, u64) {
        self.uploads
            .upload(queue, &self.texture, &self.pixels, PITCH as u32, 4)
    }
}

#[cfg(test)]
mod tests {
    use crate::image::{ImageQuad, PositionedGlyph};
    use crate::{Draw, Quad, Renderer};
    use peniko::{Blob, ImageAlphaType, ImageData, ImageFormat, ImageQuality};
    use std::sync::Arc;

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn positioned_glyph_pressure_keeps_live_tiles_and_reclaims_inactive_page() {
        const SIDE: u32 = 128;
        const LAST: usize = (super::MAX_HEIGHT / SIDE * 4) as usize;
        let images = (0..=LAST as u8)
            .map(|index| {
                let source = ImageData {
                    data: Blob::new(Arc::new(
                        [index * 3, 30, 150, 255].repeat((SIDE * SIDE) as usize),
                    )),
                    format: ImageFormat::Rgba8,
                    alpha_type: ImageAlphaType::AlphaPremultiplied,
                    width: SIDE,
                    height: SIDE,
                };
                let rect = [
                    f32::from(index % 4) * SIDE as f32,
                    f32::from(index / 4) * SIDE as f32,
                    SIDE as f32,
                    SIDE as f32,
                ];
                let mut image = ImageQuad::new(Quad::new(rect, [1.; 4]), source);
                image.quality = ImageQuality::Low;
                image
            })
            .collect::<Vec<_>>();
        let reference: Vec<_> = images.iter().map(Draw::Image).collect();
        let atlas: Vec<_> = images
            .iter()
            .map(|image| Draw::PositionedGlyph(PositionedGlyph(image)))
            .collect();
        let mut expected = pollster::block_on(Renderer::new()).unwrap();
        let mut actual = pollster::block_on(Renderer::new()).unwrap();
        // Four columns touch their neighbors and the atlas edges. Their
        // different colors reveal any cross-tile sampling.
        let size = [super::WIDTH, super::MAX_HEIGHT + SIDE];
        let bg = [0.; 4];
        let full = expected.render_items(&reference, size, bg, 0.).unwrap();
        let last = expected
            .render_items(&reference[LAST..], size, bg, 0.)
            .unwrap();
        for _ in super::INITIAL_HEIGHT.trailing_zeros()..=super::MAX_HEIGHT.trailing_zeros() {
            assert_eq!(actual.render_items(&atlas, size, bg, 0.).unwrap(), full);
        }
        let (_, _, uploads, _) = actual.image_cache_stats();
        assert_eq!(actual.render_items(&atlas, size, bg, 0.).unwrap(), full);
        assert_eq!(actual.image_cache_stats().2, uploads);

        assert_eq!(
            actual.render_items(&atlas[LAST..], size, bg, 0.).unwrap(),
            last
        );
        assert_eq!(actual.image_cache_stats().2, uploads);
        assert_eq!(
            actual.render_items(&atlas[LAST..], size, bg, 0.).unwrap(),
            last
        );
        assert_eq!(actual.image_cache_stats().2, uploads + 1);
        assert_eq!(actual.render_items(&atlas, size, bg, 0.).unwrap(), full);
    }
}
