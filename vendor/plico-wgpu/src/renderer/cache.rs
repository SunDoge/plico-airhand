use super::*;

impl Renderer {
    pub(crate) fn validate_image_source(&self, image: &peniko::ImageData) -> Result<()> {
        crate::image::ImageCache::validate_source(&self.device, image).map(|_| ())
    }

    pub(crate) fn has_image_texture(&self, image: &peniko::ImageData) -> bool {
        self.images.has_color_texture(image)
    }

    /// CPU raster cache entries and payload bytes, in path/SVG/clip-mask order.
    /// Path bytes include gradient coverage and stroke outlines. The count refers to completed rasters.
    /// Excludes scene-owned source assets and externally retained prepared scenes.
    pub fn raster_cache_stats(&self) -> [(usize, usize); 3] {
        [self.paths.stats(), self.svgs.stats(), self.masks.stats()]
    }
    /// Release CPU path/SVG/clip rasters and the local prepared-scene snapshot.
    /// Retained final pixels remain valid; subsequent changes rebuild derived data.
    pub fn trim_raster_cache(&mut self) {
        self.clear_frame_references();
        self.prepared_cache.clear();
        self.paths = Default::default();
        self.svgs = Default::default();
        self.masks = Default::default();
    }
    /// Release immutable-image GPU textures and bindings, preserving cumulative
    /// counters and retained final pixels. Source images remain owned by the scene.
    pub fn trim_image_cache(&mut self) {
        self.clear_frame_images();
        self.images.clear();
        self.path_masks = None;
        self.positioned_glyph_atlas = None;
        self.positioned_glyph_atlas_height = crate::positioned_glyph_atlas::INITIAL_HEIGHT;
    }
    /// Cached source textures, resident texture bytes, uploads and source hits.
    /// Live CPU sources may keep their bounded GPU texture warm for short page
    /// absences; dead sources and entries idle for 240 rendered frames are swept.
    /// Includes persistent path coverage and positioned glyph pages. Native
    /// paragraph atlases and sampling bindings are counted separately.
    /// Source hits count cache lookups that find a texture already resident.
    pub fn image_cache_stats(&self) -> (usize, usize, u64, u64) {
        let (entries, bytes, uploads, hits) = self.images.stats();
        let atlas = usize::from(self.path_masks.is_some());
        let glyphs = usize::from(self.positioned_glyph_atlas.is_some());
        (
            entries + atlas + glyphs,
            bytes
                + atlas * crate::path_atlas::MaskAtlas::BYTES
                + self
                    .positioned_glyph_atlas
                    .as_ref()
                    .map_or(0, |atlas| atlas.bytes()),
            uploads,
            hits,
        )
    }

    /// Cumulative image and coverage upload payload bytes, excluding staging
    /// row padding, native paragraph atlases, and GPU-generated mipmaps.
    pub fn image_upload_bytes(&self) -> u64 {
        self.images.upload_bytes
    }
    /// Resident immutable-image sampling bindings and cumulative creations. Several
    /// bindings can share one source texture without another upload.
    pub fn image_binding_stats(&self) -> (usize, u64) {
        let (bindings, created) = self.images.binding_stats();
        (
            bindings
                + usize::from(self.path_masks.is_some())
                + usize::from(self.positioned_glyph_atlas.is_some()),
            created,
        )
    }
}
