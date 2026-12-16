#[cfg(all(target_os = "linux", feature = "system-text"))]
use super::*;

#[cfg(all(target_os = "linux", feature = "system-text"))]
impl Renderer {
    /// Shape at the requested DPI; retain this layout until text/style/DPI changes.
    /// System fallback omissions are observable through `missing_glyphs`.
    #[tracing::instrument(name="plico_wgpu.layout_text",skip_all,fields(bytes=request.text.len(),size=request.size,scale=request.scale))]
    pub fn layout_text(
        &mut self,
        request: &crate::text::TextRequest<'_>,
    ) -> Result<crate::text::GlyphLayout> {
        if self.atlas.is_none() {
            self.atlas = Some(plico_text::text::atlas::Atlas::new().context(crate::TextSnafu)?);
        }
        self.atlas
            .as_ref()
            .unwrap()
            .layout(request)
            .context(crate::TextSnafu)
    }
    pub(crate) fn trim_native_atlas(&mut self) {
        self.atlas = None;
        self.atlas_texture.ensure_size(&self.device, [1, 1]);
    }
    pub fn text_stats(&self) -> crate::text::TextStats {
        let mut stats = self.text_stats;
        if let Some(atlas) = &self.atlas {
            stats.cached_glyphs = atlas.entry_count();
            stats.atlas_cpu_bytes = atlas.pixels.len();
        }
        stats.atlas_gpu_bytes =
            (self.atlas_texture.texture.width() * self.atlas_texture.texture.height() * 4) as usize;
        stats
    }
    pub(super) fn encode_text(
        &mut self,
        run: &crate::text::TextRun<'_>,
        size: [u32; 2],
        uv_height: f32,
        mut emit: impl FnMut(Instance),
    ) -> Result<()> {
        let clip = run.validated_clip(size)?;
        if self.atlas.is_none() {
            self.atlas = Some(plico_text::text::atlas::Atlas::new().context(crate::TextSnafu)?);
        }
        let atlas = self.atlas.as_mut().unwrap();
        let side = plico_text::text::atlas::ATLAS_SIZE as f32;
        for glyph in run.layout.glyphs() {
            let x = glyph.x * run.scale + run.origin[0];
            let y = glyph.y * run.scale * run.vertical_ratio + run.origin[1];
            let (x, y, phase) = if run.continuous || run.scale != 1. {
                (x, y, 0)
            } else {
                let (x, phase) = crate::text_phase::horizontal(x, run.text_offset[0]);
                (x, crate::text_phase::vertical(y, run.text_offset[1]), phase)
            };
            let [ix, iy, iw, ih] = glyph.ink_bounds;
            // Cull before rasterization/upload. Include hinting/phase/padding fringe.
            if iw <= 0.
                || ih <= 0.
                || x + (ix + iw) * run.scale + 3. < f64::from(clip[0])
                || y + (iy + ih) * run.scale * run.vertical_ratio + 3. < f64::from(clip[1])
                || x + ix * run.scale - 3. > f64::from(clip[0] + clip[2])
                || y + iy * run.scale * run.vertical_ratio - 3. > f64::from(clip[1] + clip[3])
            {
                continue;
            }
            let entry = atlas
                .get_with_hinting(glyph, phase, !run.unhinted)
                .context(crate::TextSnafu)?;
            let [ax, ay, w, h] = entry.rect;
            let rect = [
                (x + entry.origin[0] as f64 * run.scale) as f32,
                (y + entry.origin[1] as f64 * run.scale * run.vertical_ratio) as f32,
                w as f32 * run.scale as f32,
                h as f32 * (run.scale * run.vertical_ratio) as f32,
            ];
            if rect[0] + rect[2] < clip[0]
                || rect[1] + rect[3] < clip[1]
                || rect[0] > clip[0] + clip[2]
                || rect[1] > clip[1] + clip[3]
            {
                continue;
            }
            emit(Instance {
                mask_rect: [0.; 4],
                radii: [0.; 4],
                rect,
                color: glyph
                    .foreground
                    .map_or(run.color, |rgba| rgba.map(|v| f32::from(v) / 255.)),
                color2: [0.; 4],
                border: [0.; 4],
                config: [0., 0., if entry.colored { 3. } else { 2. }, 0.],
                clip,
                gradient: [0.; 4],
                clip_params: [if run.clip_antialias { 1. } else { 0. }, 0., 0., 0.],
                uv: [
                    ax as f32 / side,
                    ay as f32 / uv_height,
                    w as f32 / side,
                    h as f32 / uv_height,
                ],
            });
        }
        Ok(())
    }
    pub(super) fn upload_glyphs(&mut self) {
        let Some(atlas) = &mut self.atlas else {
            return;
        };
        let side = plico_text::text::atlas::ATLAS_SIZE;
        let height = atlas.height();
        if height == 0 {
            return;
        }
        let previous = self.atlas_texture.texture.height();
        self.atlas_texture.ensure_size(&self.device, [side, height]);
        let mut dirty = atlas.take_dirty();
        if previous > 1 && height > previous {
            // The old GPU texture held warm glyphs absent from today's dirty list.
            dirty.retain(|[_, y, _, h]| y + h > previous);
            dirty.push([0, 0, side, previous]);
        }
        for [x, y, w, h] in dirty {
            crate::atlas_uploads::write_rect(
                &self.queue,
                &self.atlas_texture.texture,
                &atlas.pixels,
                side * 4,
                4,
                [x, y, w, h],
            );
            self.text_stats.uploaded_bytes += u64::from(w * h * 4);
            self.text_stats.uploaded_regions += 1;
        }
    }
}
