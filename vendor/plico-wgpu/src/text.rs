//! Retained system-shaped layouts, sampled at the physical pixel scale they were
//! rasterized for. No paragraph bitmap scaling and no geometric emboldening.
pub use plico_native::text::{TextRequest, atlas::GlyphLayout};
/// One text draw. Origin/clip are physical pixels; layout metrics remain logical.
#[derive(Clone, Copy)]
pub struct TextRun<'a> {
    pub layout: &'a GlyphLayout,
    pub origin: [f64; 2],
    /// Presentation-only scale of retained native coverage; defaults to exact native size.
    pub scale: f64,
    /// Vertical scale relative to the horizontal presentation scale.
    pub vertical_ratio: f64,
    pub color: [f32; 4],
    pub clip: Option<[f32; 4]>,
    pub clip_radii: [f32; 4],
    pub(crate) clip_contour: Option<[f32; 4]>,
    pub clip_antialias: bool,
    /// Default false: four horizontal phases and pixel-snapped vertical placement.
    /// True permits continuous bitmap movement, at the cost of sampling softness.
    pub continuous: bool,
    pub(crate) text_offset: [f64; 2],
    pub(crate) unhinted: bool,
}
impl<'a> TextRun<'a> {
    /// Native ink plus slack for phase quantization and antialiasing.
    pub(crate) fn ink_bounds(&self) -> Option<[f64; 4]> {
        let [left, top, right, bottom] = self.layout.ink_bounds()?;
        Some([
            self.origin[0] + left * self.scale - 4.,
            self.origin[1] + top * self.scale * self.vertical_ratio - 4.,
            self.origin[0] + right * self.scale + 4.,
            self.origin[1] + bottom * self.scale * self.vertical_ratio + 4.,
        ])
    }

    pub(crate) fn validated_clip(&self, size: [u32; 2]) -> crate::Result<[f32; 4]> {
        if !self.scale.is_finite()
            || !self.vertical_ratio.is_finite()
            || self.vertical_ratio <= 0.
            || self.scale <= 0.
            || !self.origin.iter().all(|v| v.is_finite() && v.abs() < 1e9)
        {
            return Err(crate::Error::InvalidInput {
                reason: "invalid text origin or scale".into(),
            });
        }
        let clip = self
            .clip
            .unwrap_or([0., 0., size[0] as f32, size[1] as f32]);
        let mut validation = crate::Quad::new(clip, self.color);
        validation.clip = self.clip;
        validation.clip_radii = self.clip_radii;
        validation.clip_contour = self.clip_contour;
        validation.validate()?;
        Ok(clip)
    }

    pub fn new(layout: &'a GlyphLayout, origin: [f64; 2], color: [f32; 4]) -> Self {
        Self {
            layout,
            origin,
            scale: 1.,
            vertical_ratio: 1.,
            color,
            clip: None,
            clip_radii: [0.; 4],
            clip_contour: None,
            clip_antialias: false,
            continuous: false,
            text_offset: [0.; 2],
            unhinted: false,
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub struct TextStats {
    pub cached_glyphs: usize,
    pub atlas_cpu_bytes: usize,
    pub atlas_gpu_bytes: usize,
    pub uploaded_bytes: u64,
    pub uploaded_regions: u64,
    pub recycled_frames: u64,
}
