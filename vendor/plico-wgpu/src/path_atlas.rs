//! Pack device-space path coverage into a persistent texture.

use peniko::ImageData;
use rustc_hash::FxHashMap;

use crate::atlas_shelves::AtlasShelves;
use crate::atlas_uploads::AtlasUploads;

const WIDTH: u32 = 512;
const MAX_HEIGHT: u32 = 512;
const MAX_PATH_SIDE: u32 = 128;

/// Long-lived masks grow from the top; transient masks grow from the bottom.
/// The renderer reclaims transient rows only after submitting the previous
/// frame, so queue order keeps replacement writes after its draws.
pub(crate) struct MaskAtlas {
    texture: wgpu::Texture,
    pub(crate) binding: std::rc::Rc<crate::image::GpuImage>,
    pixels: Vec<u8>,
    slots: FxHashMap<MaskKey, [f32; 4]>,
    transient_slots: FxHashMap<MaskKey, [f32; 4]>,
    previous_transient: FxHashMap<MaskKey, [f32; 4]>,
    vacant_tiles: FxHashMap<[u32; 2], Vec<[u32; 2]>>,
    transient_added: bool,
    transient_exhausted: bool,
    lasting: AtlasShelves,
    transient: AtlasShelves,
    uploads: AtlasUploads,
    pub(crate) full: bool,
    pub(crate) unsubmitted: bool,
}

type MaskKey = (u64, u32, u32);

impl MaskAtlas {
    pub(crate) const BYTES: usize = (WIDTH * MAX_HEIGHT) as usize;

    pub(crate) fn clip_placement(tile: [f32; 4]) -> f32 {
        // Encode texel coordinates exactly without increasing the per-draw
        // instance size or the uniforms used by backdrop compositing.
        let x = tile[0] * WIDTH as f32;
        let y = tile[1] * MAX_HEIGHT as f32;
        -(1. + x + y * WIDTH as f32)
    }

    pub(crate) fn accepts(image: &ImageData, texture_limit: u32) -> bool {
        Self::accepts_size([image.width, image.height], texture_limit)
    }

    pub(crate) fn accepts_size([width, height]: [u32; 2], texture_limit: u32) -> bool {
        width > 0
            && height > 0
            && width <= MAX_PATH_SIDE
            && height <= MAX_PATH_SIDE
            && texture_limit >= WIDTH
    }

    pub(crate) fn new(device: &wgpu::Device, layout: &wgpu::BindGroupLayout) -> Self {
        let texture = crate::texture::create_2d(
            device,
            Some("Plico persistent path coverage"),
            crate::texture::extent_2d([WIDTH, MAX_HEIGHT]),
            1,
            wgpu::TextureFormat::R8Unorm,
            wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        );
        let binding = crate::image::GpuImage::from_layer(device, layout, &texture);
        Self {
            texture,
            binding,
            pixels: vec![0; Self::BYTES],
            slots: FxHashMap::default(),
            transient_slots: FxHashMap::default(),
            previous_transient: FxHashMap::default(),
            vacant_tiles: FxHashMap::default(),
            transient_added: false,
            transient_exhausted: false,
            lasting: AtlasShelves::default(),
            transient: AtlasShelves::default(),
            uploads: AtlasUploads::default(),
            full: false,
            unsubmitted: false,
        }
    }

    pub(crate) fn begin_frame(
        &mut self,
        sources_unchanged: bool,
        mut retains_source: impl FnMut(u64) -> bool,
    ) {
        debug_assert!(!self.unsubmitted);
        let vacant_tiles = &mut self.vacant_tiles;
        let transient_added = std::mem::take(&mut self.transient_added);
        // Recheck only when the scene or the atlas has new entries to consider.
        if !sources_unchanged || transient_added {
            self.transient_slots.retain(|&(id, width, height), tile| {
                if retains_source(id) {
                    return true;
                }
                let x = (tile[0] * WIDTH as f32) as u32 - 1;
                let y = (tile[1] * MAX_HEIGHT as f32) as u32 - 1;
                vacant_tiles
                    .entry([width + 2, height + 2])
                    .or_default()
                    .push([x, y]);
                false
            });
        }

        let exhausted = std::mem::take(&mut self.transient_exhausted);
        self.previous_transient.clear();
        if self.transient_slots.is_empty()
            || (exhausted && vacant_tiles.values().any(|tiles| !tiles.is_empty()))
        {
            // Repack only after capacity pressure. Matching vacant tiles can
            // otherwise be overwritten in place without reuploading live ones.
            std::mem::swap(&mut self.previous_transient, &mut self.transient_slots);
            self.transient.clear();
            vacant_tiles.clear();
        }
    }

    pub(crate) fn place(&mut self, image: &ImageData, retain: bool) -> Option<([f32; 4], bool)> {
        self.place_tile(
            image.data.id(),
            [image.width, image.height],
            retain,
            |destination, stride| {
                crate::coverage_pixels::copy_tile(
                    image.data.data(),
                    [image.width, image.height],
                    destination,
                    stride,
                );
            },
        )
    }

    pub(crate) fn place_coverage(
        &mut self,
        image: &crate::mask::CoveragePixels,
        retain: bool,
    ) -> Option<([f32; 4], bool)> {
        let size = [image.width, image.height];
        self.place_tile(image.data.id(), size, retain, |destination, stride| {
            crate::coverage_pixels::copy_coverage_tile(
                image.data.data(),
                size,
                destination,
                stride,
            );
        })
    }

    fn place_tile(
        &mut self,
        id: u64,
        [source_width, source_height]: [u32; 2],
        retain: bool,
        write: impl FnOnce(&mut [u8], usize),
    ) -> Option<([f32; 4], bool)> {
        let key = (id, source_width, source_height);
        if let Some(&tile) = self
            .slots
            .get(&key)
            .or_else(|| self.transient_slots.get(&key))
        {
            self.unsubmitted = true;
            return Some((tile, true));
        }
        if self.full {
            return None;
        }
        let (width, height) = (source_width + 2, source_height + 2);
        let free = MAX_HEIGHT - self.lasting.reserved - self.transient.reserved;
        let lasting = retain || self.previous_transient.contains_key(&key);
        let origin = lasting
            .then(|| {
                self.lasting
                    .place([width, height], [WIDTH, MAX_HEIGHT], free, false)
            })
            .flatten();
        let (origin, slots) = if let Some(origin) = origin {
            (origin, &mut self.slots)
        } else {
            self.full |= lasting && height > MAX_HEIGHT - self.lasting.reserved;
            let size = [width, height];
            let origin = self
                .vacant_tiles
                .get_mut(&size)
                .and_then(Vec::pop)
                .or_else(|| self.transient.place(size, [WIDTH, MAX_HEIGHT], free, true));
            let Some(origin) = origin else {
                self.transient_exhausted = true;
                return None;
            };
            self.transient_added = true;
            (origin, &mut self.transient_slots)
        };
        let [x, y] = origin;
        self.unsubmitted = true;
        write(&mut self.pixels[(y * WIDTH + x) as usize..], WIDTH as usize);
        self.uploads.push([x, y, x + width, y + height]);
        let tile = [
            (x + 1) as f32 / WIDTH as f32,
            (y + 1) as f32 / MAX_HEIGHT as f32,
            source_width as f32 / WIDTH as f32,
            source_height as f32 / MAX_HEIGHT as f32,
        ];
        slots.insert(key, tile);
        Some((tile, false))
    }

    pub(crate) fn upload(&mut self, queue: &wgpu::Queue) -> (u64, u64) {
        self.uploads
            .upload(queue, &self.texture, &self.pixels, WIDTH, 1)
    }
}
