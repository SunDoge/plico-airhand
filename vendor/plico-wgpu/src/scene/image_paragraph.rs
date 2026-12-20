//! Raster paragraph placement shared by DirectWrite, CoreText and Canvas2D.
//! Linux emits atlas glyphs instead of precomposited images.
use super::{Renderer, Result, axis_scales, device_quad, paragraph_raster};
use crate::image::ImageQuad;
use kurbo::{Affine, Rect};
use plico_text::ParagraphRequest;
use std::sync::Arc;

impl Renderer {
    pub(super) fn prepare_image_paragraph(
        &mut self,
        request: &Arc<ParagraphRequest>,
        transform: Affine,
        text_offset: [f64; 2],
        clip: Rect,
        index: usize,
        mut emit: impl FnMut(ImageQuad),
    ) -> Result<Option<Rect>> {
        let ([sx, sy], [x, y]) = axis_scales(transform, index)?;
        // DirectWrite can bypass grid fitting even at native density.
        let unhinted = cfg!(target_os = "windows") && request.raster_unhinted;
        let (request, density) = paragraph_raster(request, sx, index)?;
        let (rx, ry) = (sx / density, sy / density);
        let (bx, by, phase) = crate::text_phase::place(
            [x, y],
            text_offset,
            [rx == 1. && !unhinted, ry == 1. && !unhinted],
        );
        #[cfg(not(target_arch = "wasm32"))]
        let phase = f64::from(phase) * 0.25;

        #[cfg(target_os = "windows")]
        let images = {
            let mut estimate = Rect::ZERO;
            let visible = |[left, top, right, bottom]: [f32; 4]| {
                // Allow for native precision, grid fitting and pixel snapping.
                let margin = 2. * sx + 2.;
                estimate = Rect::new(
                    x + f64::from(left) * sx,
                    y + f64::from(top) * sy,
                    x + f64::from(right) * sx,
                    y + f64::from(bottom) * sy,
                )
                .inflate(margin, margin);
                !estimate.intersect(clip).is_zero_area()
            };
            let Some(images) = self
                .text_system()?
                .paragraph_images(request, density, phase, unhinted, visible)
                .map_err(|source| crate::Error::Paragraph { source })?
            else {
                return Ok(Some(estimate));
            };
            images
        };
        #[cfg(target_os = "macos")]
        let (images, clip, ink) = {
            let local_clip = [
                (clip.x0 - bx) / rx,
                (clip.y0 - by) / ry,
                (clip.x1 - bx) / rx,
                (clip.y1 - by) / ry,
            ];
            let paragraph = self
                .text_system()?
                .paragraph_images(request, density, phase, local_clip)
                .map_err(|source| crate::Error::Paragraph { source })?;
            let mut clip = clip;
            if let Some(height) = paragraph.clip_height {
                clip.y1 = clip.y1.min(by + height * ry).max(clip.y0);
            }
            let [left, top, right, bottom] = paragraph.ink;
            let ink = if paragraph.ink == [0.; 4] {
                Rect::ZERO
            } else {
                Rect::new(
                    bx + phase + left * sx,
                    by + top * sy,
                    bx + phase + right * sx,
                    by + bottom * sy,
                )
                .inflate(3., 3.)
            };
            (paragraph.images, clip, Some(ink))
        };
        #[cfg(target_arch = "wasm32")]
        let runs = self
            .web_paragraph_image(request, density, phase)?
            .into_iter();
        #[cfg(not(target_arch = "wasm32"))]
        let runs = images
            .iter()
            .map(|(image, origin)| (image, origin.map(f64::from)));
        #[cfg(target_os = "windows")]
        let mut bounds: Option<Rect> = None;
        for (image, [ox, oy]) in runs {
            let left = bx + ox * rx;
            let top = by + oy * ry;
            let width = f64::from(image.width);
            let height = f64::from(image.height);
            #[cfg(target_os = "windows")]
            let rect = {
                let rect = Rect::new(left, top, left + width * rx, top + height * ry);
                bounds = Some(bounds.map_or(rect, |b| b.union(rect)));
                if rect.intersect(clip).is_zero_area() {
                    continue;
                }
                rect
            };
            #[cfg(not(target_os = "windows"))]
            let rect = Rect::new(left, top, bx + (ox + width) * rx, by + (oy + height) * ry);
            #[cfg(not(target_arch = "wasm32"))]
            let image = image.clone();
            emit(ImageQuad::new(device_quad(rect, clip), image));
        }
        #[cfg(target_os = "windows")]
        let ink = Some(bounds.unwrap_or(Rect::ZERO));
        #[cfg(target_arch = "wasm32")]
        let ink = None; // Use the submitted image bounds.
        Ok(ink)
    }
}
