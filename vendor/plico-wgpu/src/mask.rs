//! Coverage-mask intersection for nonrectangular clip stacks.
use crate::byte_lru::ByteLru;
use crate::{Error, Result};
use kurbo::Rect;
use peniko::{Blob, ImageData};
use std::{rc::Rc, sync::Arc};
/// A retained physical-pixel alpha mask. Rect must be integer aligned, with
/// dimensions equal to the source image. Drawing outside it has zero coverage.
pub struct CoverageMask<T = ImageData> {
    pub image: T,
    pub rect: [f32; 4],
}
/// Physical coverage stored in row-major order, one byte per pixel.
#[derive(Clone)]
pub struct CoveragePixels {
    pub(crate) data: Blob<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) transparent_center: Option<[u32; 4]>,
}
impl CoveragePixels {
    pub(crate) fn new(data: Vec<u8>, width: u32, height: u32) -> Self {
        debug_assert_eq!(data.len(), width as usize * height as usize);
        Self {
            data: Blob::new(Arc::new(data)),
            width,
            height,
            transparent_center: None,
        }
    }

    pub(crate) fn with_transparent_center(mut self) -> Self {
        let [width, height] = [self.width as usize, self.height as usize];
        if width < 64 || height < 64 {
            return self;
        }
        // Start inside the rounded corners and verify each proposed row.
        let left = width / 8;
        let right = width - left;
        let center = height / 2;
        let pixels = self.data.data();
        let empty = |row: usize| {
            pixels[row * width + left..row * width + right]
                .iter()
                .all(|&pixel| pixel == 0)
        };
        if !empty(center) {
            return self;
        }
        let top = (0..center).rev().take_while(|&row| empty(row)).count();
        let bottom = (center + 1..height).take_while(|&row| empty(row)).count();
        // Leave one texel of zero coverage around the skipped rectangle.
        if top + bottom > 1 {
            self.transparent_center = Some([
                (left + 1) as u32,
                (center - top + 1) as u32,
                (right - 1) as u32,
                (center + bottom) as u32,
            ]);
        }
        self
    }
}
impl<T> CoverageMask<T> {
    pub(crate) fn bounds(&self) -> Rect {
        let [x, y, w, h] = self.rect;
        Rect::new(x as f64, y as f64, (x + w) as f64, (y + h) as f64)
    }
}
type Key = (u64, u64, i64, i64);
pub(crate) struct MaskCache {
    entries: ByteLru<Key, CoveragePixels>,
    empty: Option<CoveragePixels>,
}
impl Default for MaskCache {
    fn default() -> Self {
        Self {
            entries: ByteLru::new(256),
            empty: None,
        }
    }
}
impl MaskCache {
    pub fn stats(&self) -> (usize, usize) {
        self.entries.stats()
    }
    #[tracing::instrument(level = "debug", target = "plico::perf", name = "wgpu.mask", skip_all)]
    pub fn intersect(
        &mut self,
        image: CoveragePixels,
        bounds: Rect,
        parent: Option<&CoverageMask<CoveragePixels>>,
    ) -> Result<Rc<CoverageMask<CoveragePixels>>> {
        let Some(parent) = parent else {
            // The child raster already covers its own bounds; keep whatever
            // fractional edge the clip geometry produced clamped to it.
            let [x0, y0, x1, y1] = [
                bounds.x0.floor(),
                bounds.y0.floor(),
                (bounds.x1.ceil() as i64).min((bounds.x0 as i64) + image.width as i64) as f64,
                (bounds.y1.ceil() as i64).min((bounds.y0 as i64) + image.height as i64) as f64,
            ];
            return Ok(Rc::new(CoverageMask {
                image,
                rect: [x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32],
            }));
        };
        let outer = parent.bounds();
        // Align outward to whole pixels: CoverageMask rects must be integer
        // (the renderer validates it), and HiDPI blur halos inflate clips to
        // fractional bounds. Ceil keeps the mask covering everything the
        // floating-point intersection did, clamped back into the child image
        // so the rasterized coverage stays the source of the dimensions.
        let rect = bounds.intersect(outer);
        let rect = Rect::new(
            rect.x0.floor(),
            rect.y0.floor(),
            (rect.x1.ceil() as i64)
                .min((bounds.x0 as i64) + image.width as i64)
                .max(rect.x0.floor() as i64) as f64,
            (rect.y1.ceil() as i64)
                .min((bounds.y0 as i64) + image.height as i64)
                .max(rect.y0.floor() as i64) as f64,
        );
        // An empty intersection is represented by an all-zero one-pixel mask;
        // the independent clip rectangle prevents it from drawing anything.
        if rect.width() <= 0. || rect.height() <= 0. {
            return Ok(Rc::new(CoverageMask {
                image: self
                    .empty
                    .get_or_insert_with(|| CoveragePixels::new(vec![0], 1, 1))
                    .clone(),
                rect: [0., 0., 1., 1.],
            }));
        }
        // Float world-coordinate precision must not turn coverage indexing into
        // an out-of-bounds read when very large translated content is clipped.
        let child_x = (rect.x0 - bounds.x0) as usize;
        let child_y = (rect.y0 - bounds.y0) as usize;
        let parent_x = (rect.x0 - outer.x0) as usize;
        let parent_y = (rect.y0 - outer.y0) as usize;
        let width = rect.width() as usize;
        let height = rect.height() as usize;
        if child_x + width > image.width as usize
            || child_y + height > image.height as usize
            || parent_x + width > parent.image.width as usize
            || parent_y + height > parent.image.height as usize
        {
            return Err(Error::InvalidInput {
                reason: "clip bounds exceed mask pixel dimensions".into(),
            });
        }
        let key = (
            image.data.id(),
            parent.image.data.id(),
            (bounds.x0 - outer.x0) as i64,
            (bounds.y0 - outer.y0) as i64,
        );
        let data = if let Some(image) = self.entries.get(&key) {
            image.clone()
        } else {
            let (w, h) = (rect.width() as u32, rect.height() as u32);
            let bytes = width * height;
            // Keep the original limit on the covered area.
            if bytes > 16 * 1024 * 1024 {
                return Err(Error::InvalidInput {
                    reason: "clip intersection exceeds 16 MiB".into(),
                });
            }
            let child_stride = image.width as usize;
            let parent_stride = parent.image.width as usize;
            let pixels = crate::coverage_pixels::intersect(
                &image.data.data()[child_y * child_stride + child_x..],
                &parent.image.data.data()[parent_y * parent_stride + parent_x..],
                [child_stride, parent_stride],
                [width, height],
            );
            let image = CoveragePixels::new(pixels, w, h);
            self.entries
                .put(key, image.clone(), bytes, 64 * 1024 * 1024);
            image
        };
        Ok(Rc::new(CoverageMask {
            image: data,
            rect: [
                rect.x0 as f32,
                rect.y0 as f32,
                rect.width() as f32,
                rect.height() as f32,
            ],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translated_intersection_retains_one_byte_per_pixel() {
        let mut cache = MaskCache::default();
        let outer = cache
            .intersect(
                CoveragePixels::new(vec![0, 64, 128, 255, 255, 192, 128, 0], 4, 2),
                Rect::new(0., 0., 4., 2.),
                None,
            )
            .unwrap();
        let pixels = CoveragePixels::new(vec![0, 32, 64, 255, 128, 0], 3, 2);
        let bounds = Rect::new(2., 0., 5., 2.);
        let first = cache
            .intersect(pixels.clone(), bounds, Some(&outer))
            .unwrap();
        assert_eq!(first.rect, [2., 0., 2., 2.]);
        assert_eq!(first.image.data.data(), &[0, 32, 128, 0]);
        assert_eq!(cache.stats(), (1, 4));
        let second = cache.intersect(pixels, bounds, Some(&outer)).unwrap();
        assert_eq!(first.image.data.id(), second.image.data.id());
    }
}
