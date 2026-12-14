//! Immutable image resources, separate from the glyph atlas and bounded by bytes.
use crate::bindings;
use crate::{Error, Quad, Result};
use peniko::{Blob, Extend, ImageAlphaType, ImageData, ImageFormat, ImageQuality, WeakBlob};
use rustc_hash::{FxBuildHasher, FxHashSet};
use std::{
    cell::OnceCell,
    collections::HashMap,
    num::{NonZeroU64, NonZeroUsize},
    rc::Rc,
};

pub(crate) fn premultiplied_rgba([width, height]: [u32; 2], pixels: Vec<u8>) -> ImageData {
    ImageData {
        data: Blob::new(std::sync::Arc::new(pixels)),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
        width,
        height,
    }
}

/// A physical-pixel textured quad. UVs are normalized source coordinates.
pub struct ImageQuad {
    pub quad: Quad,
    pub image: ImageData,
    /// Source origin and extent. For an affine path in the atlas, this
    /// places its local UVs inside the shared texture after clamping.
    pub uv: [f32; 4],
    /// Optional physical-world to normalized-source affine UV map.
    /// Geometry coverage is supplied separately by the quad/active clip mask.
    pub uv_transform: Option<[f32; 6]>,
    pub quality: ImageQuality,
    /// Convert sampled RGB to luminance without changing alpha or the texture.
    pub grayscale: bool,
    /// Optional color for sampling the source as an alpha mask.
    pub tint: Option<ImageTint>,
    /// Source extension along the horizontal and vertical axes.
    pub extend: [Extend; 2],
    pub alpha: f32,
}

/// A pixel-aligned, nearest-sampled glyph raster from scene preparation.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct PositionedGlyph<'a>(pub(crate) &'a ImageQuad);

/// Device-space coverage painted with a tint during composition.
pub struct CoveragePath {
    pub(crate) quad: Quad,
    pub(crate) image: crate::mask::CoveragePixels,
    pub(crate) tint: CoverageTint,
    pub(crate) grayscale: bool,
}

pub(crate) enum CoverageTint {
    Path([u8; 4]),
    Image([f32; 4]),
    Gradient(Box<crate::scene::path_gradient::PathGradient>),
}

#[derive(Clone, Copy)]
pub enum ImageTint {
    /// Straight RGBA color for an image alpha mask.
    Color([f32; 4]),
    /// Premultiplied bytes for a path coverage mask.
    PathCoverage([u8; 4]),
}

/// A physical-pixel quad sampling a texture produced outside the renderer.
pub struct ExternalImageQuad {
    pub quad: Quad,
    pub surface: plico_renderer::ExternalSurface,
    pub alpha: f32,
}
impl ImageQuad {
    pub(crate) fn validate(&self) -> Result<()> {
        self.quad.validate()?;
        validate_sampling(self.alpha, &self.uv)?;
        self.uv_transform
            .map_or(Ok(()), |matrix| validate_sampling(self.alpha, &matrix))
    }

    pub(crate) fn may_minify(&self) -> bool {
        if self.uv_transform.is_some() {
            return true;
        }
        let [x, y, width, height] = self.quad.rect;
        let source = [self.image.width as f32, self.image.height as f32];
        // An aligned 1:1 draw has an exact one-texel footprint. Preserve the
        // interpolation margin for other rectangles near native resolution.
        if self.uv == [0., 0., 1., 1.]
            && [width, height] == source
            && x.fract() == 0.
            && y.fract() == 0.
        {
            return false;
        }
        // Like MyGO's drawBitmap, compare the selected source area to its
        // destination. A cropped picture can magnify even in a small quad.
        let [_, _, u_span, v_span] = self.uv;
        width < u_span.abs() * source[0] * 1.01 || height < v_span.abs() * source[1] * 1.01
    }

    pub(crate) fn mip_lod(&self, levels: u32) -> f32 {
        if levels <= 1 || self.quality == ImageQuality::Low {
            return 0.;
        }
        let width = self.image.width as f32;
        let height = self.image.height as f32;
        // The UV mapping is affine over the quad. Its screen-space slope
        // stays constant across fragments, including across repeat seams.
        let footprint = if let Some([xx, yx, xy, yy, _, _]) = self.uv_transform {
            (xx * width)
                .hypot(yx * height)
                .max((xy * width).hypot(yy * height))
        } else {
            let [_, _, uv_width, uv_height] = self.uv;
            (uv_width.abs() * width / self.quad.rect[2])
                .max(uv_height.abs() * height / self.quad.rect[3])
        };
        footprint.max(1.).log2().min((levels - 1) as f32)
    }

    pub(crate) fn transformed_path_atlas_tile(&self) -> Option<[f32; 4]> {
        (self.uv_transform.is_some()
            && matches!(self.tint, Some(ImageTint::PathCoverage(_)))
            && self.uv != [0., 0., 1., 1.])
        .then_some(self.uv)
    }

    /// Construct a full-source image with bilinear sampling, pad extension and
    /// full opacity. Fields can be adjusted for explicit low-level replay.
    pub fn new(quad: Quad, image: ImageData) -> Self {
        Self {
            quad,
            image,
            uv: [0., 0., 1., 1.],
            uv_transform: None,
            quality: ImageQuality::Medium,
            grayscale: false,
            tint: None,
            extend: [Extend::Pad; 2],
            alpha: 1.,
        }
    }
}
pub(crate) fn validate_sampling(alpha: f32, uv: &[f32]) -> Result<()> {
    if !(0. ..=1.).contains(&alpha) || !uv.iter().all(|value| value.is_finite()) {
        return Err(Error::InvalidInput {
            reason: "invalid image alpha/UV".into(),
        });
    }
    Ok(())
}
pub(crate) struct ImageSampling {
    pub quality: ImageQuality,
    pub extend: [Extend; 2],
    pub mipmaps: bool,
    pub sample_mips: bool,
}

#[derive(PartialEq, Eq)]
pub(crate) struct ImageBindingKey {
    source: Key,
    quality: ImageQuality,
    extend: [Extend; 2],
    sample_mips: bool,
}

impl ImageSampling {
    fn needs_mips(&self) -> bool {
        self.sample_mips && self.mipmaps && self.quality != ImageQuality::Low
    }

    pub(crate) fn binding_key(&self, image: &ImageData) -> ImageBindingKey {
        ImageBindingKey {
            source: source_key(image, self.mipmaps, false),
            quality: self.quality,
            extend: self.extend,
            sample_mips: self.needs_mips(),
        }
    }
}

impl ImageBindingKey {
    fn mask(source: Key) -> Self {
        Self {
            source,
            quality: ImageQuality::Low,
            extend: [Extend::Pad; 2],
            sample_mips: false,
        }
    }
}

type Key = (u64, u32, u32, u8);
const TEXTURE_CACHE_ENTRIES: usize = 256;
const TEXTURE_CACHE_BYTES: usize = 128 * 1024 * 1024;
const MIN_MIP_SIDE: u32 = 64;
const ALPHA_ONLY: u8 = 1 << 6;
const MIP_CHAIN: u8 = 1 << 7;

fn mip_chain_allocation(size: wgpu::Extent3d, base_bytes: usize) -> (u32, usize) {
    let levels = size.max_mips(wgpu::TextureDimension::D2);
    let mut bytes = base_bytes;
    for level in 1..levels {
        let mip = size.mip_level_size(level, wgpu::TextureDimension::D2);
        bytes += mip.width as usize * mip.height as usize * 4;
        if bytes > TEXTURE_CACHE_BYTES {
            return (1, base_bytes);
        }
    }
    (levels, bytes)
}

fn source_key(image: &ImageData, mipmaps: bool, alpha_only: bool) -> Key {
    // A sampler change cannot alter the allocation when no mip chain fits.
    let mipmaps = mipmaps && image.width.min(image.height) >= MIN_MIP_SIDE;
    (
        image.data.id(),
        image.width,
        image.height,
        image.format as u8
            | ((image.alpha_type as u8) << 4)
            | (u8::from(alpha_only) * ALPHA_ONLY)
            | (u8::from(mipmaps) * MIP_CHAIN),
    )
}
enum UploadSource<'a> {
    Image(&'a ImageData),
    Coverage(&'a crate::mask::CoveragePixels),
}
pub(crate) struct GpuImage {
    pub bind: wgpu::BindGroup,
    // Pass explicitly: WebGL2 GLSL ES 3.0 has no textureQueryLevels.
    pub mip_levels: u32,
}
struct TextureEntry {
    // The base level is ready; enqueue the GPU chain on the first filtered draw.
    deferred_mips: bool,
    texture: wgpu::Texture,
    source: WeakBlob<u8>,
    used: u64,
    bytes: usize,
    primary: Option<(u8, Rc<GpuImage>)>,
    additional: HashMap<u8, Rc<GpuImage>>,
}

/// Image samplers share device lifetime with the pipelines. Filtering and
/// addressing are independent of texture identity and mip view.
#[derive(Default)]
pub(crate) struct ImageSamplers {
    entries: [OnceCell<wgpu::Sampler>; 18],
}

impl ImageSamplers {
    fn get(
        &self,
        device: &wgpu::Device,
        quality: ImageQuality,
        extend: [Extend; 2],
    ) -> &wgpu::Sampler {
        let linear = quality != ImageQuality::Low;
        let mode = |extend| match extend {
            Extend::Pad => (0, wgpu::AddressMode::ClampToEdge),
            Extend::Repeat => (1, wgpu::AddressMode::Repeat),
            Extend::Reflect => (2, wgpu::AddressMode::MirrorRepeat),
        };
        let (u, address_mode_u) = mode(extend[0]);
        let (v, address_mode_v) = mode(extend[1]);
        self.entries[usize::from(linear) * 9 + u * 3 + v].get_or_init(|| {
            let filter = if linear {
                wgpu::FilterMode::Linear
            } else {
                wgpu::FilterMode::Nearest
            };
            device.create_sampler(&wgpu::SamplerDescriptor {
                address_mode_u,
                address_mode_v,
                mag_filter: filter,
                min_filter: filter,
                mipmap_filter: wgpu::MipmapFilterMode::Linear,
                ..Default::default()
            })
        })
    }
}

pub(crate) struct ImageCache {
    entries: lru::LruCache<Key, TextureEntry, FxBuildHasher>,
    samplers: Rc<ImageSamplers>,
    mip_generator: Option<crate::mipmap::MipGenerator>,
    // Textures whose base level is staged but whose mip commands have not yet
    // reached the queue. Keep these across failed/abandoned frames so retrying
    // cannot sample uninitialized levels.
    pending_mips: Vec<wgpu::Texture>,
    frame_sources: FxHashSet<u64>,
    source_snapshot: Option<NonZeroU64>,
    frame: u64,
    frame_open: bool,
    #[cfg(test)]
    force_cpu_mips: bool,
    bytes: usize,
    pub uploads: u64,
    pub upload_bytes: u64,
    pub hits: u64,
    bindings: usize,
    binding_creations: u64,
}
impl Default for ImageCache {
    fn default() -> Self {
        Self::with_samplers(Rc::default())
    }
}
impl ImageCache {
    pub(crate) fn with_samplers(samplers: Rc<ImageSamplers>) -> Self {
        Self {
            entries: lru::LruCache::with_hasher(
                NonZeroUsize::new(TEXTURE_CACHE_ENTRIES).unwrap(),
                FxBuildHasher,
            ),
            samplers,
            bytes: 0,
            mip_generator: None,
            pending_mips: Vec::new(),
            frame_sources: FxHashSet::default(),
            source_snapshot: None,
            frame: 0,
            frame_open: false,
            #[cfg(test)]
            force_cpu_mips: false,
            uploads: 0,
            upload_bytes: 0,
            hits: 0,
            bindings: 0,
            binding_creations: 0,
        }
    }
    pub(crate) fn supports_mipmaps(image: &ImageData) -> bool {
        image.width.min(image.height) >= 64
    }

    pub(crate) fn has_color_texture(&self, image: &ImageData) -> bool {
        self.entries.contains(&source_key(image, true, false))
    }

    pub(crate) fn validate_source(device: &wgpu::Device, image: &ImageData) -> Result<usize> {
        let bytes = image
            .format
            .size_in_bytes(image.width, image.height)
            .ok_or_else(|| Error::InvalidInput {
                reason: "image byte size overflow".into(),
            })?;
        let limit = device.limits().max_texture_dimension_2d;
        if image.width == 0
            || image.height == 0
            || image.width > limit
            || image.height > limit
            || bytes > 128 * 1024 * 1024
            || image.data.data().len() < bytes
        {
            return Err(Error::InvalidInput {
                reason: "image exceeds dimensions/128 MiB limit or has truncated pixels".into(),
            });
        }
        if !matches!(image.format, ImageFormat::Rgba8 | ImageFormat::Bgra8) {
            return Err(Error::Unsupported {
                command: 0,
                reason: "image pixel format".into(),
            });
        }
        Ok(bytes)
    }

    #[cfg(test)]
    pub fn force_cpu_mips(&mut self) {
        self.force_cpu_mips = true;
    }
    pub fn get(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        image: &ImageData,
        binding: &ImageBindingKey,
    ) -> Result<Rc<GpuImage>> {
        debug_assert_eq!(
            binding.source,
            source_key(image, binding.source.3 & MIP_CHAIN != 0, false)
        );
        self.get_internal(device, queue, layout, UploadSource::Image(image), binding)
    }
    pub fn get_mask(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        image: &ImageData,
    ) -> Result<Rc<GpuImage>> {
        self.get_internal(
            device,
            queue,
            layout,
            UploadSource::Image(image),
            &ImageBindingKey::mask(source_key(image, false, true)),
        )
    }
    pub(crate) fn validate_coverage(
        device: &wgpu::Device,
        image: &crate::mask::CoveragePixels,
    ) -> Result<()> {
        let limit = device.limits().max_texture_dimension_2d;
        if image.width == 0 || image.height == 0 || image.width > limit || image.height > limit {
            return Err(Error::InvalidInput {
                reason: "coverage exceeds texture dimensions".into(),
            });
        }
        Ok(())
    }

    pub fn get_coverage(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        image: &crate::mask::CoveragePixels,
    ) -> Result<Rc<GpuImage>> {
        self.get_internal(
            device,
            queue,
            layout,
            UploadSource::Coverage(image),
            &ImageBindingKey::mask((image.data.id(), image.width, image.height, ALPHA_ONLY)),
        )
    }

    fn get_internal(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layout: &wgpu::BindGroupLayout,
        source: UploadSource<'_>,
        binding: &ImageBindingKey,
    ) -> Result<Rc<GpuImage>> {
        let ImageBindingKey {
            source: key,
            quality,
            extend,
            sample_mips,
        } = *binding;
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.used = self.frame;
            if entry.deferred_mips && sample_mips {
                self.pending_mips.push(entry.texture.clone());
                entry.deferred_mips = false;
            }
            self.hits += 1;
            let (image, created) = entry.binding(device, layout, &self.samplers, quality, extend);
            self.bindings += usize::from(created);
            self.binding_creations += u64::from(created);
            return Ok(image);
        }
        let (_, width, height, flags) = key;
        let alpha_only = flags & ALPHA_ONLY != 0;
        let data = match source {
            UploadSource::Image(image) => &image.data,
            UploadSource::Coverage(image) => &image.data,
        };
        let _upload =
            tracing::debug_span!(target: "plico::perf", "wgpu.upload_image", width, height)
                .entered();
        let mut pixels = match source {
            UploadSource::Coverage(image) => {
                Self::validate_coverage(device, image)?;
                std::borrow::Cow::Borrowed(data.data())
            }
            UploadSource::Image(image) => {
                let bytes = Self::validate_source(device, image)?;
                let _preparation =
                    tracing::debug_span!(target: "plico::perf", "wgpu.prepare_image_bytes",
                    bytes, format=?image.format, alpha=?image.alpha_type)
                    .entered();
                let source = &data.data()[..bytes];
                if alpha_only {
                    std::borrow::Cow::Owned(crate::coverage_pixels::extract_alpha(source))
                } else if image.format == ImageFormat::Rgba8
                    && image.alpha_type != ImageAlphaType::Alpha
                {
                    std::borrow::Cow::Borrowed(source)
                } else {
                    let mut pixels = source.to_vec();
                    if image.alpha_type == ImageAlphaType::Alpha {
                        crate::image_pixels::premultiply_rgba(
                            &mut pixels,
                            image.format == ImageFormat::Bgra8,
                        );
                    } else {
                        for pixel in pixels.as_chunks_mut::<4>().0 {
                            pixel.swap(0, 2);
                        }
                    }
                    std::borrow::Cow::Owned(pixels)
                }
            }
        };
        let size = crate::texture::extent_2d([width, height]);
        // A mip extent is determined by its level. Count the allocation here
        // and derive extents on demand for the levels uploaded by the CPU.
        let (levels, texture_bytes) = if flags & MIP_CHAIN != 0 {
            mip_chain_allocation(size, pixels.len())
        } else {
            (1, pixels.len())
        };
        let gpu_mips = levels > 1 && crate::mipmap::MipGenerator::supported(device);
        #[cfg(test)]
        let gpu_mips = gpu_mips && !self.force_cpu_mips;
        let deferred_mips = gpu_mips && !sample_mips;
        let allocation = tracing::debug_span!(target: "plico::perf", "wgpu.allocate_image",
            levels, texture_bytes, gpu_mips)
        .entered();
        // Prefer allocations whose CPU blob has been released.
        let compatible = |old: &Key, entry: &TextureEntry| {
            old.1 == key.1
                && old.2 == key.2
                && old.3 == key.3
                && entry.bytes == texture_bytes
                && entry
                    .texture
                    .usage()
                    .contains(wgpu::TextureUsages::STORAGE_BINDING)
                    == gpu_mips
                && entry.used != self.frame
                && !self.frame_sources.contains(&old.0)
        };
        let released = self.released_allocation(compatible);
        let eviction = if released.is_none() {
            self.eviction_candidate(texture_bytes)
        } else {
            None
        };
        let donor = released.or_else(|| {
            // A live CPU snapshot can outlast its GPU cache entry, as in
            // streamed video. Reuse the allocation only when this key
            // would already be evicted by the ordinary cache policy.
            let old = eviction?;
            let entry = self.entries.peek(&old)?;
            (compatible(&old, entry)
                && entry.has_reusable_binding(quality, extend, deferred_mips)
                && !self.pending_mips.contains(&entry.texture))
            .then_some(old)
        });
        let previous = donor.map(|old| self.entries.pop(&old).expect("texture reuse candidate"));
        let texture = previous
            .as_ref()
            .map(|entry| entry.texture.clone())
            .unwrap_or_else(|| {
                crate::texture::create_2d(
                    device,
                    Some("Plico immutable image"),
                    size,
                    levels,
                    if alpha_only {
                        wgpu::TextureFormat::R8Unorm
                    } else {
                        wgpu::TextureFormat::Rgba8Unorm
                    },
                    wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST
                        | if gpu_mips {
                            wgpu::TextureUsages::STORAGE_BINDING
                        } else {
                            wgpu::TextureUsages::empty()
                        },
                )
            });
        drop(allocation);
        let mut previous_size = [width, height];
        let upload_levels = if gpu_mips { 1 } else { levels };
        for level in 0..upload_levels {
            let extent = size.mip_level_size(level, wgpu::TextureDimension::D2);
            let [width, height] = [extent.width, extent.height];
            if level > 0 {
                pixels = std::borrow::Cow::Owned(
                    tracing::debug_span!(target: "plico::perf", "wgpu.cpu_mip", level)
                        .in_scope(|| area_reduce(&pixels, previous_size, [width, height])),
                );
            }
            let staging = tracing::debug_span!(target: "plico::perf", "wgpu.stage_image_level",
                level, bytes=pixels.len())
            .entered();
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    mip_level: level,
                    ..texture.as_image_copy()
                },
                &pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * if alpha_only { 1 } else { 4 }),
                    rows_per_image: Some(height),
                },
                extent,
            );
            self.upload_bytes += pixels.len() as u64;
            drop(staging);
            previous_size = [width, height];
        }
        if gpu_mips && !deferred_mips {
            self.pending_mips.push(texture.clone());
        }
        // The cache is unchanged since selecting the eviction candidate unless
        // an equal-sized donor already made room for the new entry.
        let mut eviction = eviction.filter(|_| previous.is_none());
        while let Some(key) = eviction {
            self.evict(&key);
            eviction = self.eviction_candidate(texture_bytes);
        }
        let mut entry = if let Some(mut previous) = previous {
            previous.deferred_mips = deferred_mips;
            previous.source = data.downgrade();
            previous.used = self.frame;
            previous
        } else {
            self.bytes += texture_bytes;
            TextureEntry {
                deferred_mips,
                texture,
                source: data.downgrade(),
                used: self.frame,
                bytes: texture_bytes,
                primary: None,
                additional: HashMap::new(),
            }
        };
        let (binding, created) = entry.binding(device, layout, &self.samplers, quality, extend);
        self.entries.put(key, entry);
        self.bindings += usize::from(created);
        self.binding_creations += u64::from(created);
        self.uploads += 1;
        tracing::trace!(
            target: "plico::perf::image",
            source_id = data.id(),
            source_width = width,
            source_height = height,
            alpha_only,
            "uploaded immutable texture"
        );
        Ok(binding)
    }

    fn evict(&mut self, key: &Key) {
        let entry = self.entries.pop(key).expect("cache eviction candidate");
        self.bytes -= entry.bytes;
        self.bindings -= usize::from(entry.primary.is_some()) + entry.additional.len();
    }

    fn eviction_candidate(&self, additional_bytes: usize) -> Option<Key> {
        if self.bytes + additional_bytes > TEXTURE_CACHE_BYTES {
            return self.entries.peek_lru().map(|(key, _)| *key);
        }
        if self.entries.len() == self.entries.cap().get() {
            // Tiny masks can turn over without forcing a large image reupload.
            self.entries
                .iter()
                .rev()
                .find(|(_, entry)| entry.bytes <= TEXTURE_CACHE_BYTES / TEXTURE_CACHE_ENTRIES)
                .or_else(|| self.entries.peek_lru())
                .map(|(key, _)| *key)
        } else {
            None
        }
    }
    fn released_allocation(&self, compatible: impl Fn(&Key, &TextureEntry) -> bool) -> Option<Key> {
        // Hits and new entries move to the MRU end. Until finish_frame
        // stamps retained sources without promoting them, a current-frame
        // LRU entry proves every entry is ineligible as a donor.
        if self.frame_open
            && self
                .entries
                .peek_lru()
                .is_none_or(|(_, entry)| entry.used == self.frame)
        {
            return None;
        }
        self.entries.iter().find_map(|(old, entry)| {
            (compatible(old, entry) && entry.source.upgrade().is_none()).then_some(*old)
        })
    }
    /// Return whether the frame can reuse its existing source membership table.
    pub fn begin_frame(&mut self, source_snapshot: Option<NonZeroU64>) -> bool {
        self.frame = self.frame.wrapping_add(1);
        self.frame_open = true;
        if source_snapshot.is_some() && source_snapshot == self.source_snapshot {
            return true;
        }
        self.source_snapshot = source_snapshot;
        self.frame_sources.clear();
        false
    }
    /// Register a source owned by the frame's draw stream through finish_frame.
    pub fn retain_source(&mut self, id: u64) {
        self.frame_sources.insert(id);
    }
    pub(crate) fn retains_source(&self, id: u64) -> bool {
        self.frame_sources.contains(&id)
    }
    pub(crate) fn access_count(&self) -> u64 {
        self.uploads.wrapping_add(self.hits)
    }
    pub fn finish_frame(&mut self) {
        const GRACE_FRAMES: u64 = 240;

        self.frame_open = false;
        let stale: Vec<_> = self
            .entries
            .iter_mut()
            .filter_map(|(key, entry)| {
                if self.frame_sources.contains(&entry.source.id()) {
                    entry.used = self.frame;
                    return None;
                }
                (self.frame.wrapping_sub(entry.used) > GRACE_FRAMES
                    || entry.source.upgrade().is_none())
                .then_some(*key)
            })
            .collect();
        for key in stale {
            self.evict(&key);
        }
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.frame_open = false;
        self.frame_sources.clear();
        self.source_snapshot = None;
        self.mip_generator = None;
        self.pending_mips.clear();
        self.bytes = 0;
        self.bindings = 0;
    }
    pub fn binding_stats(&self) -> (usize, u64) {
        (self.bindings, self.binding_creations)
    }
    pub fn count_shared_binding(&mut self) {
        self.binding_creations += 1;
    }
    pub fn stats(&self) -> (usize, usize, u64, u64) {
        (self.entries.len(), self.bytes, self.uploads, self.hits)
    }

    /// Encode every uncommitted mip chain into one command buffer. The
    /// textures stay pending until the renderer actually submits the frame;
    /// an abandoned surface acquisition can therefore encode them again.
    pub fn pending_mip_commands(&mut self, device: &wgpu::Device) -> Option<wgpu::CommandBuffer> {
        if self.pending_mips.is_empty() {
            return None;
        }
        let generator = self.mip_generator.get_or_insert_with(|| {
            tracing::debug_span!(target: "plico::perf", "wgpu.compile_mip_pipeline")
                .in_scope(|| crate::mipmap::MipGenerator::new(device))
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Plico image mip chains"),
        });
        for texture in &self.pending_mips {
            generator.encode(device, &mut encoder, texture);
        }
        Some(
            tracing::debug_span!(target: "plico::perf", "wgpu.finish_mips")
                .in_scope(|| encoder.finish()),
        )
    }

    /// The frame submission containing the pending mip commands reached the
    /// queue, so retries no longer need to regenerate them.
    pub fn commit_pending_mips(&mut self) {
        self.pending_mips.clear();
    }

    #[cfg(test)]
    pub fn pending_mip_count(&self) -> usize {
        self.pending_mips.len()
    }
}

impl TextureEntry {
    fn has_reusable_binding(
        &self,
        quality: ImageQuality,
        extend: [Extend; 2],
        base_only: bool,
    ) -> bool {
        self.additional.is_empty()
            && self.primary.as_ref().is_some_and(|(mode, image)| {
                *mode == Self::binding_mode(quality, extend, base_only)
                    && Rc::strong_count(image) == 1
            })
    }

    fn binding_mode(quality: ImageQuality, extend: [Extend; 2], base_only: bool) -> u8 {
        quality as u8
            | ((extend[0] as u8) << 2)
            | ((extend[1] as u8) << 4)
            | (u8::from(base_only) << 6)
    }

    fn binding(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        samplers: &ImageSamplers,
        quality: ImageQuality,
        extend: [Extend; 2],
    ) -> (Rc<GpuImage>, bool) {
        let base_only = self.deferred_mips;
        let key = Self::binding_mode(quality, extend, base_only);
        if let Some((mode, image)) = &self.primary
            && *mode == key
        {
            return (image.clone(), false);
        }
        if let Some(image) = self.additional.get(&key) {
            return (image.clone(), false);
        }
        let sampler = samplers.get(device, quality, extend);
        let mip_levels = if base_only {
            1
        } else {
            self.texture.mip_level_count()
        };
        let view = self.texture.create_view(&wgpu::TextureViewDescriptor {
            mip_level_count: Some(mip_levels),
            ..Default::default()
        });
        let bind = bindings::group(
            device,
            Some("Plico image binding"),
            layout,
            [
                wgpu::BindingResource::TextureView(&view),
                wgpu::BindingResource::Sampler(sampler),
            ],
        );

        let image = Rc::new(GpuImage { bind, mip_levels });
        if self.primary.is_none() {
            self.primary = Some((key, image.clone()));
        } else {
            self.additional.insert(key, image.clone());
        }
        (image, true)
    }
}

impl GpuImage {
    pub(crate) fn from_layer(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        texture: &wgpu::Texture,
    ) -> Rc<Self> {
        Self::from_view(device, layout, &texture.create_view(&Default::default()))
    }
    pub(crate) fn from_view(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        view: &wgpu::TextureView,
    ) -> Rc<Self> {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let bind = bindings::group(
            device,
            Some("Plico isolated layer"),
            layout,
            [
                wgpu::BindingResource::TextureView(view),
                wgpu::BindingResource::Sampler(&sampler),
            ],
        );
        Rc::new(Self {
            bind,
            mip_levels: 1,
        })
    }
}

/// Exact area weights for each reduction, including odd dimensions. Inputs are
/// premultiplied encoded RGBA; identical weights preserve RGB <= alpha.
pub(crate) fn area_reduce(source: &[u8], size: [u32; 2], target: [u32; 2]) -> Vec<u8> {
    let [sw, sh] = size;
    let [dw, dh] = target;
    if sw == dw * 2 && sh == dh * 2 {
        crate::image_pixels::reduce_rgba_2x(source, target)
    } else {
        area_reduce_weighted(source, size, target)
    }
}

// A mip step covers at most three source pixels per axis, including 3 -> 1.
struct AreaWeights {
    taps: [(usize, u64); 3],
    len: usize,
}
fn axis_weights(source: u32, target: u32, stride: usize) -> Vec<AreaWeights> {
    (0..target)
        .map(|position| {
            let start = position * source;
            let end = (position + 1) * source;
            let first = start / target;
            let last = end.div_ceil(target);
            let mut weights = AreaWeights {
                taps: [(0, 0); 3],
                len: (last - first) as usize,
            };
            for (slot, index) in (first..last).enumerate() {
                let weight = ((index + 1) * target).min(end) - (index * target).max(start);
                weights.taps[slot] = (index as usize * stride, u64::from(weight));
            }
            weights
        })
        .collect()
}
fn area_reduce_weighted(source: &[u8], [sw, sh]: [u32; 2], [dw, dh]: [u32; 2]) -> Vec<u8> {
    let horizontal = axis_weights(sw, dw, 4);
    let vertical = axis_weights(sh, dh, sw as usize * 4);
    let denominator = u64::from(sw) * u64::from(sh);
    let mut output = vec![0; dw as usize * dh as usize * 4];
    for (row, destination) in vertical
        .iter()
        .zip(output.chunks_exact_mut(dw as usize * 4))
    {
        for (column, pixel) in horizontal.iter().zip(destination.as_chunks_mut::<4>().0) {
            let mut sums = [0u64; 4];
            for &(y, wy) in &row.taps[..row.len] {
                for &(x, wx) in &column.taps[..column.len] {
                    let weight = wx * wy;
                    let offset = x + y;
                    for channel in 0..4 {
                        sums[channel] += u64::from(source[offset + channel]) * weight;
                    }
                }
            }
            for channel in 0..4 {
                pixel[channel] = ((sums[channel] + denominator / 2) / denominator) as u8;
            }
        }
    }
    output
}

#[cfg(test)]
fn area_reduce_reference(source: &[u8], [sw, sh]: [u32; 2], [dw, dh]: [u32; 2]) -> Vec<u8> {
    let mut output = vec![0; dw as usize * dh as usize * 4];
    let denominator = u64::from(sw) * u64::from(sh);
    for y in 0..dh {
        for x in 0..dw {
            let mut sums = [0u64; 4];
            for sy in y * sh / dh..((y + 1) * sh).div_ceil(dh) {
                let wy = ((sy + 1) * dh).min((y + 1) * sh) - (sy * dh).max(y * sh);
                for sx in x * sw / dw..((x + 1) * sw).div_ceil(dw) {
                    let wx = ((sx + 1) * dw).min((x + 1) * sw) - (sx * dw).max(x * sw);
                    let weight = u64::from(wx) * u64::from(wy);
                    let offset = (sy as usize * sw as usize + sx as usize) * 4;
                    for channel in 0..4 {
                        sums[channel] += u64::from(source[offset + channel]) * weight;
                    }
                }
            }
            let offset = (y as usize * dw as usize + x as usize) * 4;
            for channel in 0..4 {
                output[offset + channel] = ((sums[channel] + denominator / 2) / denominator) as u8;
            }
        }
    }
    output
}

#[cfg(test)]
mod mip_tests {
    use super::*;

    #[test]
    fn mip_allocation_counts_odd_extents_and_drops_chains_over_budget() {
        let allocation = |width: u32, height: u32| {
            mip_chain_allocation(
                crate::texture::extent_2d([width, height]),
                width as usize * height as usize * 4,
            )
        };
        assert_eq!(allocation(65, 67), (7, 23_008));
        assert_eq!(allocation(128, 1), (8, 1020));
        assert_eq!(allocation(8192, 4096), (1, TEXTURE_CACHE_BYTES));
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn equivalent_image_filters_share_device_samplers() {
        let renderer = pollster::block_on(crate::Renderer::new()).unwrap();
        let gpu = renderer.external_gpu_context();
        let cache = ImageSamplers::default();
        for u in [Extend::Pad, Extend::Repeat, Extend::Reflect] {
            for v in [Extend::Pad, Extend::Repeat, Extend::Reflect] {
                let extend = [u, v];
                let low = cache.get(&gpu.device, ImageQuality::Low, extend);
                let medium = cache.get(&gpu.device, ImageQuality::Medium, extend);
                let high = cache.get(&gpu.device, ImageQuality::High, extend);
                assert!(std::ptr::eq(medium, high));
                assert!(!std::ptr::eq(low, high));
            }
        }
        assert!(cache.entries.iter().all(|entry| entry.get().is_some()));
    }

    #[test]
    fn image_lod_uses_screen_space_uv_slopes() {
        let data = peniko::ImageData {
            data: peniko::Blob::new(std::sync::Arc::new(vec![0; 64 * 32 * 4])),
            width: 64,
            height: 32,
            format: peniko::ImageFormat::Rgba8,
            alpha_type: peniko::ImageAlphaType::AlphaPremultiplied,
        };
        let mut image = ImageQuad::new(Quad::new([0., 0., 16., 16.], [1.; 4]), data);
        assert_eq!(image.mip_lod(7), 2.);
        image.uv = [0.25, 1., 0.5, -1.];
        assert_eq!(image.mip_lod(7), 1.);
        image.uv_transform = Some([0., -0.125, 0.03125, 0., 4., -3.]);
        assert_eq!(image.mip_lod(7), 2.);
        assert_eq!(image.mip_lod(2), 1.);
        assert_eq!(image.mip_lod(1), 0.);
        image.quality = ImageQuality::Low;
        assert_eq!(image.mip_lod(7), 0.);
    }
    #[test]
    fn odd_area_reduction_preserves_edges_and_premultiplied_alpha() {
        let source = [vec![0; 8], vec![255; 4]].concat();
        assert_eq!(area_reduce(&source, [3, 1], [1, 1]), [85; 4]);
        let pixels = [vec![100, 20, 0, 100], vec![0; 4]].concat();
        assert_eq!(area_reduce(&pixels, [2, 1], [1, 1]), [50, 10, 0, 50]);
        assert_eq!(area_reduce(&[128; 5 * 3 * 4], [5, 3], [2, 1]), [128; 8]);
    }
    #[test]
    fn even_reduction_matches_exact_area_weights_across_complete_chains() {
        for size in [
            [14, 40],
            [62, 66],
            [64, 64],
            [128, 96],
            [257, 193],
            [2, 128],
            [128, 2],
        ] {
            let mut pixels: Vec<u8> = (0..size[0] * size[1] * 4)
                .map(|i| ((i * 73 + i / 7) % 256) as u8)
                .collect();
            let mut current = size;
            while current != [1, 1] {
                let next = [(current[0] / 2).max(1), (current[1] / 2).max(1)];
                let expected = area_reduce_reference(&pixels, current, next);
                pixels = area_reduce(&pixels, current, next);
                assert_eq!(pixels, expected, "{current:?} -> {next:?}");
                current = next;
            }
        }
    }

    #[test]
    fn precomputed_weights_match_reference_for_small_odd_and_degenerate_sizes() {
        for width in 1..34 {
            for height in 1..18 {
                let pixels: Vec<u8> = (0..width * height * 4)
                    .map(|i| ((i * 73 + i / 7) % 256) as u8)
                    .collect();
                let target = [(width / 2).max(1), (height / 2).max(1)];
                assert_eq!(
                    area_reduce(&pixels, [width, height], target),
                    area_reduce_reference(&pixels, [width, height], target),
                    "{width}x{height}"
                );
            }
        }
    }
}
