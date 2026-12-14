//! Immutable pages for batching raster images with padded tile boundaries.

use crate::image::{ImageQuad, premultiplied_rgba};
use peniko::{ImageAlphaType, ImageData, ImageFormat};
use rustc_hash::FxHashMap;
use std::num::NonZeroUsize;

const WIDTH: u32 = 512;
const MAX_HEIGHT: u32 = 512;
const MAX_RASTER_SIDE: u32 = 128;
const MIN_RASTERS: usize = 2;

struct Page {
    slots: FxHashMap<u64, (u32, u32)>,
    image: ImageData,
}

pub(crate) struct RasterAtlas {
    pages: lru::LruCache<Vec<u64>, Page>,
}

impl Default for RasterAtlas {
    fn default() -> Self {
        Self {
            pages: lru::LruCache::new(NonZeroUsize::new(4).unwrap()),
        }
    }
}

impl RasterAtlas {
    pub(crate) fn accepts(image: &ImageData) -> bool {
        image.width.min(image.height) > 0
            && image.width.max(image.height) <= MAX_RASTER_SIDE
            && image.format == ImageFormat::Rgba8
            && image.alpha_type == ImageAlphaType::AlphaPremultiplied
            && image.data.len() >= (image.width * image.height * 4) as usize
    }

    // A stable set of sources keeps the same texture even when its draws move.
    // Each cached page is bounded by WIDTH * MAX_HEIGHT pixels.
    pub(crate) fn pack(
        &mut self,
        images: &mut [ImageQuad],
        candidates: &[usize],
        texture_limit: u32,
    ) {
        if candidates.len() < 2 || texture_limit < WIDTH {
            return;
        }
        let mut unique = FxHashMap::default();
        let mut area = 0;
        for &index in candidates {
            let image = &images[index].image;
            if let std::collections::hash_map::Entry::Vacant(slot) = unique.entry(image.data.id()) {
                if !Self::accepts(image) {
                    return;
                }
                area += (image.width + 2) * (image.height + 2);
                if area > WIDTH * MAX_HEIGHT {
                    return;
                }
                slot.insert(index);
            }
        }
        if unique.len() < 2 {
            return;
        }
        let mut key: Vec<_> = unique.keys().copied().collect();
        key.sort_unstable();
        if let Some(page) = self.pages.get(&key) {
            page.apply(images, candidates);
            return;
        }
        let mut indices: Vec<_> = unique.into_values().collect();
        indices.sort_unstable_by_key(|&index| std::cmp::Reverse(images[index].image.height));
        if let Some(page) = build_page(images, &indices, WIDTH, 2, Some(key.len())) {
            page.apply(images, candidates);
            self.pages.put(key, page);
        }
    }
}

pub(crate) fn pack(images: &mut [ImageQuad], candidates: &mut [usize], texture_limit: u32) {
    if candidates.len() < MIN_RASTERS || texture_limit < WIDTH {
        return;
    }
    candidates.sort_unstable_by_key(|&index| std::cmp::Reverse(images[index].image.height));
    // A frame with fewer paths may still benefit from one upload even when
    // its coverage would leave the default-width page mostly empty.
    for width in [WIDTH, 256, 128, 64, 32] {
        if let Some(page) = build_page(images, candidates, width, MIN_RASTERS, None) {
            page.apply(images, candidates);
            return;
        }
    }
}

fn build_page(
    images: &[ImageQuad],
    candidates: &[usize],
    page_width: u32,
    min_rasters: usize,
    required_slots: Option<usize>,
) -> Option<Page> {
    let mut positions = Vec::with_capacity(candidates.len());
    let mut slots = FxHashMap::default();
    let (mut x, mut y, mut shelf) = (0, 0, 0);
    let mut source_pixels = 0;
    for &index in candidates {
        let image = &images[index].image;
        if image.width > MAX_RASTER_SIDE
            || image.height > MAX_RASTER_SIDE
            || image.width + 2 > page_width
        {
            continue;
        }
        let id = image.data.id();
        if slots.contains_key(&id) {
            continue;
        }
        let (width, height) = (image.width + 2, image.height + 2);
        if x + width > page_width {
            x = 0;
            y += shelf;
            shelf = 0;
        }
        if y + height > MAX_HEIGHT {
            break;
        }
        positions.push((index, x, y));
        slots.insert(id, (x, y));
        x += width;
        shelf = shelf.max(height);
        source_pixels += image.width * image.height;
    }
    if positions.len() < min_rasters || required_slots.is_some_and(|count| slots.len() != count) {
        return None;
    }
    // Round only the height, so similarly sized animated pages can reuse an
    // allocation. Avoid increasing traffic for very sparse batches.
    let height = (y + shelf).next_multiple_of(16);
    if required_slots.is_none() && page_width * height > 2 * source_pixels {
        return None;
    }
    let _pack = tracing::debug_span!(
        target: "plico::perf",
        "wgpu.path_atlas_repack",
        width = page_width,
        height,
        slots = positions.len(),
    )
    .entered();
    let mut pixels = vec![0; (page_width * height * 4) as usize];
    for &(index, x, y) in &positions {
        let offset = ((y * page_width + x) * 4) as usize;
        copy_padded_rgba(
            &images[index].image,
            &mut pixels[offset..],
            page_width as usize * 4,
        );
    }
    Some(Page {
        image: premultiplied_rgba([page_width, height], pixels),
        slots,
    })
}

fn copy_padded_rgba(image: &ImageData, target: &mut [u8], pitch: usize) {
    let stride = image.width as usize * 4;
    let source = image.data.data();
    // Duplicate the edge texels so the antialiasing fringe keeps pad sampling.
    for row in 0..image.height as usize + 2 {
        let src_y = row.saturating_sub(1).min(image.height as usize - 1);
        let original = &source[src_y * stride..][..stride];
        let target = &mut target[row * pitch..][..stride + 8];
        target[..4].copy_from_slice(&original[..4]);
        target[4..stride + 4].copy_from_slice(original);
        target[stride + 4..].copy_from_slice(&original[stride - 4..]);
    }
}

impl Page {
    fn apply(&self, images: &mut [ImageQuad], candidates: &[usize]) {
        let (pw, ph) = (self.image.width as f32, self.image.height as f32);
        for &index in candidates {
            let image = &mut images[index];
            let Some(&(x, y)) = self.slots.get(&image.image.data.id()) else {
                continue;
            };
            image.uv = [
                (x + 1) as f32 / pw,
                (y + 1) as f32 / ph,
                image.image.width as f32 / pw,
                image.image.height as f32 / ph,
            ];
            image.image = self.image.clone();
        }
    }
}
