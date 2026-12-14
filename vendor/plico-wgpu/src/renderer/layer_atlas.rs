//! Pack independent leaf layers into one RGBA8 color pass. A viewport keeps
//! each layer's existing projection, and its scissor confines all writes.
//! The parent samples the resulting tiles in its normal painter order.
use super::{
    layers::{LayerRasterKey, LayerVersion},
    runs::OrderedRun,
    *,
};
use rustc_hash::FxHashMap;

use super::layer_content as content;
mod frames;
mod quads;
use frames::AtlasFrames;
use std::rc::Rc;

const SIDE: u32 = 1024;
const WIDE_SIDE: u32 = 2048;
const MAX_TILES: usize = 64;
// Small atlases are faster to scan in place.
const INDEX_MIN_TILES: usize = 48;
const MAX_TILE_INSTANCES: usize = 1024;
// Cover the intervening writes of a quarter-pixel phase cycle.
const CONTENT_HISTORY_WRITES: u8 = 3;
const INSTANCE_BYTES: u64 = std::mem::size_of::<Instance>() as u64;

#[derive(Default)]
pub(super) struct LayerAtlas {
    pub(super) last_used_frame: u64,
    target: Option<AtlasTarget>,
    frames: Option<AtlasFrames>,
    atlas_frame: Option<(FrameUniform, wgpu::BindGroup)>,
    instances: Option<wgpu::Buffer>,
    scratch: Vec<PassScratch>,
    runs: Vec<RunFlush>,
    placements: Vec<(usize, [u32; 4])>,
    committed: Vec<TileVersion>,
    committed_slots: FxHashMap<LayerRasterKey, usize>,
    content_slots: FxHashMap<u64, usize>,
    content_scratch: content::Content,
    pending: Option<AtlasWrite>,
}

#[derive(Clone)]
struct TileVersion {
    rect: [u32; 4],
    version: LayerVersion,
    content: Option<Rc<content::Content>>,
    unused_writes: u8,
}

struct AtlasWrite {
    replacement: Option<AtlasTarget>,
    versions: Vec<TileVersion>,
}

// Visit rectangles in ascending x order, advancing through blocked intervals
// in one pass per candidate row. A blocked row can first improve at the
// bottom edge of one of its obstacles.
fn vacant_origin(
    [width, height]: [u32; 2],
    bounds: [u32; 2],
    placed: impl Iterator<Item = [u32; 4]> + Clone,
) -> Option<[u32; 2]> {
    let max_x = bounds[0].checked_sub(width)?;
    let max_y = bounds[1].checked_sub(height)?;
    let mut y = 0;
    while y <= max_y {
        let mut next_y = bounds[1];
        let mut x = 0;
        for [left, top, w, h] in placed.clone() {
            if left >= x + width {
                break;
            }
            let right = left + w;
            let bottom = top + h;
            if x < right && y < bottom && top < y + height {
                next_y = next_y.min(bottom);
                x = right;
                if x > max_x {
                    break;
                }
            }
        }
        if x <= max_x {
            return Some([x, y]);
        }
        y = next_y;
    }
    None
}

struct AtlasTarget {
    texture: wgpu::Texture,
    size: [u32; 2],
    view: wgpu::TextureView,
    image: std::rc::Rc<crate::image::GpuImage>,
}

impl AtlasTarget {
    fn new(renderer: &Renderer, size: [u32; 2]) -> Self {
        let texture = crate::texture::create_2d(
            &renderer.device,
            Some("Plico isolated color atlas"),
            crate::texture::extent_2d(size),
            1,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
        );
        let view = texture.create_view(&Default::default());
        let image = crate::image::GpuImage::from_view(
            &renderer.device,
            &renderer.atlas_texture.layout,
            &view,
        );
        Self {
            texture,
            size,
            view,
            image,
        }
    }
}

impl LayerAtlas {
    pub(super) fn finish_writes(&mut self, submitted: bool) {
        if let Some(pending) = self.pending.take()
            && submitted
        {
            if let Some(target) = pending.replacement {
                self.target = Some(target);
            }
            self.committed = pending.versions;
            self.committed_slots.clear();
            self.content_slots.clear();
            if self.committed.len() >= INDEX_MIN_TILES {
                self.committed_slots.reserve(self.committed.len());
                for (slot, tile) in self.committed.iter().enumerate() {
                    self.committed_slots
                        .entry(tile.version.key())
                        .or_insert(slot);
                }
            }
            for (slot, tile) in self.committed.iter().enumerate() {
                if let Some(content) = &tile.content {
                    self.content_slots.entry(content.hash).or_insert(slot);
                }
            }
        }
    }

    fn retained(&self, layer: &crate::scene::PreparedLayer) -> Option<(usize, &TileVersion)> {
        if self.committed_slots.is_empty() {
            self.committed
                .iter()
                .enumerate()
                .find(|(_, tile)| tile.version.matches(layer, None))
        } else {
            let &slot = self
                .committed_slots
                .get(&LayerRasterKey::for_layer(layer, None))?;
            Some((slot, &self.committed[slot]))
        }
    }

    fn retained_content(&self, content: &content::Content) -> Option<(usize, &TileVersion)> {
        let &slot = self.content_slots.get(&content.hash)?;
        let tile = &self.committed[slot];
        // A hash hit only selects a candidate, never proves pixel equivalence.
        (tile.content.as_deref() == Some(content)).then_some((slot, tile))
    }

    pub(super) fn bytes(&self) -> u64 {
        self.target
            .iter()
            .chain(
                self.pending
                    .iter()
                    .filter_map(|write| write.replacement.as_ref()),
            )
            .map(|target| u64::from(target.size[0]) * u64::from(target.size[1]) * 4)
            .sum::<u64>()
            + self.frames.as_ref().map_or(0, AtlasFrames::bytes)
            + FrameUniform::SIZE * u64::from(self.atlas_frame.is_some())
            + self.instances.as_ref().map_or(0, wgpu::Buffer::size)
    }

    pub(super) fn staging_bytes(&self) -> usize {
        self.scratch
            .iter()
            .map(PassScratch::instance_bytes)
            .sum::<usize>()
            + self.runs.capacity() * std::mem::size_of::<RunFlush>()
            + self.placements.capacity() * std::mem::size_of::<(usize, [u32; 4])>()
            + self.frames.as_ref().map_or(0, AtlasFrames::staging_bytes)
            + self.content_scratch.scratch_bytes()
            + self
                .committed
                .iter()
                .filter_map(|tile| tile.content.as_deref())
                .map(content::Content::bytes)
                .sum::<usize>()
    }

    pub(super) fn trim_scratch(&mut self) {
        self.scratch = Vec::new();
        self.runs = Vec::new();
        self.placements = Vec::new();
        self.content_scratch = content::Content::default();
    }

    fn clear_scratch_references(&mut self) {
        for scratch in &mut self.scratch {
            scratch.clear_references();
        }
    }
}

struct Tile {
    origin: [u32; 2],
    world_origin: [f32; 2],
    size: [u32; 2],
    instances: std::ops::Range<u64>,
    runs: std::ops::Range<usize>,
}

impl Tile {
    fn frame_uniform(&self) -> [f32; 12] {
        let [w, h] = self.size;
        let [x, y] = self.world_origin;
        let [left, top] = self.origin;
        [
            w as f32,
            h as f32,
            0.,
            1.,
            0.,
            0.,
            0.,
            0.,
            x,
            y,
            left as f32,
            top as f32,
        ]
    }
}

#[derive(Default)]
pub(super) struct AtlasLayers {
    packed_slot: Option<usize>,
    next_packed: usize,
    standalone: Vec<(usize, usize)>,
    next_standalone: usize,
}

impl AtlasLayers {
    pub(super) fn at(
        &mut self,
        atlas: Option<&LayerAtlas>,
        draw_index: usize,
    ) -> Option<(usize, [f32; 4])> {
        if let Some(slot) = self.packed_slot
            && let Some(&(index, tile)) =
                atlas.and_then(|atlas| atlas.placements.get(self.next_packed))
            && index == draw_index
        {
            self.next_packed += 1;
            return Some((slot, tile.map(|p| p as f32)));
        }
        if let Some(&(index, slot)) = self.standalone.get(self.next_standalone)
            && index == draw_index
        {
            self.next_standalone += 1;
            return Some((slot, [0.; 4]));
        }
        None
    }
}

fn append_tile_runs(scratch: &PassScratch, force_general: bool, out: &mut Vec<RunFlush>) -> bool {
    let start = out.len();
    let mut index = 0;
    let mut pending: Option<OrderedRun> = None;
    while index < scratch.instances.len() {
        let next = OrderedRun::plan(
            &scratch.instances,
            &scratch.scissors,
            index,
            scratch.instances.len(),
            force_general,
        );
        if next.backdrop.is_some() {
            out.truncate(start);
            return false;
        }
        index = next.draw.end;
        if !pending
            .as_mut()
            .is_some_and(|previous| previous.try_join(&next))
            && let Some(previous) = pending.replace(next)
        {
            out.push(previous.draw);
        }
    }
    out.extend(pending.map(|run| run.draw));
    true
}

#[cfg(test)]
mod tests;

impl Renderer {
    fn atlas_candidate(
        &self,
        index: usize,
        layer: &crate::scene::PreparedLayer,
        width_limit: u32,
    ) -> bool {
        let [_, _, w, h] = layer.quad.rect;
        if w <= 0. || h <= 0. || w > width_limit as f32 || h > SIDE as f32 {
            return false;
        }
        layer.alpha != 0.
            && layer.raster_filter().is_none()
            && !layer.quad.clip.is_some_and(|r| r[2] <= 0. || r[3] <= 0.)
            && !self.occlusion_scratch[0]
                .get(index)
                .is_some_and(|info| info.culled)
            && layer.scene.is_atlas_leaf()
    }

    pub(super) fn encode_atlas_layers(
        &mut self,
        items: DrawSource<'_>,
        _size: [u32; 2],
        encoder: &mut wgpu::CommandEncoder,
        partial_frame: bool,
    ) -> Result<AtlasLayers> {
        let mut layers = items.layers().peekable();
        if layers.peek().is_none() {
            return Ok(AtlasLayers::default());
        }
        let texture_limit = self.layer_texture_limit();
        let enabled = texture_limit >= SIDE;
        #[cfg(test)]
        let enabled = enabled && !self.force_separate_layers;
        let width_limit = if texture_limit >= WIDE_SIDE {
            WIDE_SIDE
        } else {
            SIDE
        };
        let first = if enabled {
            layers.find(|&(index, layer)| self.atlas_candidate(index, layer, width_limit))
        } else {
            None
        };
        // Avoid allocating an atlas for a single layer. Once it exists,
        // retain its tiles even when just one is visible.
        let needs_second = self
            .layer_atlas
            .as_ref()
            .is_none_or(|atlas| atlas.target.is_none());
        let second = if needs_second && first.is_some() {
            layers.find(|&(index, layer)| self.atlas_candidate(index, layer, width_limit))
        } else {
            None
        };
        let Some(first) = first.filter(|_| !needs_second || second.is_some()) else {
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            self.prepare_layer_text(items, _size, &[])?;
            return Ok(AtlasLayers::default());
        };
        let mut prefetched = std::iter::once(first).chain(second);
        let mut atlas = self.layer_atlas.take().unwrap_or_default();
        atlas.runs.clear();
        atlas.placements.clear();
        let mut tiles = Vec::new();
        let mut bindings = AtlasLayers::default();
        let mut claimed = [None; MAX_TILES];
        let mut dirty = Vec::new();
        let mut extent = [0, 0];
        let target_size = atlas.target.as_ref().map_or([0, 0], |target| target.size);
        // Refill one buffer on hits. Only dirty tiles take ownership of it.
        let mut content = std::mem::take(&mut atlas.content_scratch);
        // Claim matching tiles before assigning any writes. A later layer
        // may still sample a tile even after its painter order changes.
        for _ in 0..MAX_TILES {
            let Some((index, layer)) = prefetched.next().or_else(|| {
                layers.find(|&(index, layer)| self.atlas_candidate(index, layer, width_limit))
            }) else {
                break;
            };
            if let Some(raster) = self.reuse_layer_raster(layer, None) {
                let slot = self.intern_frame_image(raster.image);
                bindings.standalone.push((index, slot));
                continue;
            }
            let exact = atlas.retained(layer);
            let comparable = exact.is_none() && content.update(layer).is_some();
            let retained =
                exact.or_else(|| atlas.retained_content(comparable.then_some(&content)?));
            #[cfg(test)]
            let retained = retained.filter(|_| !self.force_layer_repaint);
            if let Some((slot, tile)) = retained {
                let [x, y, w, h] = tile.rect;
                claimed[slot].get_or_insert(layer);
                extent[0] = extent[0].max(x + w);
                extent[1] = extent[1].max(y + h);
                atlas.placements.push((index, tile.rect));
            } else {
                let [x, y, w, h] = layer.quad.rect;
                let content = comparable
                    .then(|| Rc::new(std::mem::take(&mut content)))
                    .or_else(|| exact.and_then(|(_, tile)| tile.content.clone()));
                dirty.push((index, layer, [x, y], [w as u32, h as u32], content));
            }
        }
        atlas.content_scratch = content;
        // Only confirmed hits are skipped. Dirty tiles still need their glyphs
        // whether they are packed into the atlas or drawn separately.
        #[cfg(all(target_os = "linux", feature = "system-text"))]
        if let Err(error) = self.prepare_layer_text(items, _size, &atlas.placements) {
            self.layer_atlas = atlas.target.is_some().then_some(atlas);
            return Err(error);
        }
        let reused = atlas.placements.len();
        let keep_unselected = !dirty.is_empty();
        #[cfg(test)]
        let keep_unselected = keep_unselected && !self.force_layer_repaint;
        let dormant: Vec<_> = if keep_unselected {
            atlas
                .committed
                .iter()
                .zip(&claimed)
                .filter_map(|(tile, layer)| {
                    // A local content key can prove a later match after the
                    // prepared scene it was rendered from has been released.
                    (layer.is_none()
                        && ((partial_frame && tile.version.is_live())
                            || (tile.content.is_some()
                                && tile.unused_writes < CONTENT_HISTORY_WRITES)))
                        .then_some(tile)
                })
                .collect()
        } else {
            Vec::new()
        };
        // All-hit frames leave the committed versions in place. Build new
        // version records only when assigning space to dirty tiles.
        let mut versions = Vec::new();
        if !dirty.is_empty() {
            versions.extend(
                atlas
                    .committed
                    .iter()
                    .zip(claimed.iter().copied())
                    .filter_map(|(tile, layer)| {
                        Some(TileVersion {
                            rect: tile.rect,
                            version: LayerVersion::new(layer?, None),
                            content: tile.content.clone(),
                            unused_writes: 0,
                        })
                    }),
            );
            versions.sort_unstable_by_key(|tile| tile.rect[0]);
        }
        // First try to fit new tiles without touching any live version,
        // even if damage selection omitted it from this frame's draw list.
        let mut protected = Vec::new();
        if !dormant.is_empty() {
            protected.extend(versions.iter().map(|tile| tile.rect));
            protected.extend(dormant.iter().map(|tile| tile.rect));
            protected.sort_unstable_by_key(|rect| rect[0]);
        }
        let mut instance_count = 0;
        for (index, layer, origin, size, content) in dirty {
            let [w, h] = size;
            // Keep the square budget for narrow scenes. Expand along x
            // only when a wide layer requires it or already occupies it.
            let width = if w.max(extent[0]).max(target_size[0]) > SIDE {
                width_limit
            } else {
                SIDE
            };
            let undisturbed = (!protected.is_empty())
                .then(|| vacant_origin(size, target_size, protected.iter().copied()))
                .flatten();
            let Some([left, top]) = undisturbed
                .or_else(|| vacant_origin(size, target_size, versions.iter().map(|t| t.rect)))
                .or_else(|| vacant_origin(size, [width, SIDE], versions.iter().map(|t| t.rect)))
            else {
                continue;
            };
            let slot = tiles.len();
            if atlas.scratch.len() == slot {
                atlas.scratch.push(PassScratch::default());
            }
            let scratch = &mut atlas.scratch[slot];
            if let Err(error) = self.prepare_atlas_tile(scratch, layer, size, origin, encoder) {
                atlas.clear_scratch_references();
                self.layer_atlas = atlas.target.is_some().then_some(atlas);
                return Err(error);
            }
            let end = instance_count + scratch.instances.len();
            let upload_count =
                end + (tiles.len() + 1) * usize::from(reused > 0 || !dormant.is_empty());
            if scratch.instances.len() > MAX_TILE_INSTANCES
                || upload_count.max(1).next_power_of_two() as u64 * INSTANCE_BYTES
                    > self.device.limits().max_buffer_size
            {
                *scratch = PassScratch::default();
                continue;
            }

            let start = atlas.runs.len();
            if !append_tile_runs(scratch, self.force_general, &mut atlas.runs) {
                scratch.clear_references();
                continue;
            }
            self.frame_layer_bytes += u64::from(w) * u64::from(h) * 4;
            tiles.push(Tile {
                origin: [left, top],
                world_origin: origin,
                size,
                instances: instance_count as u64 * INSTANCE_BYTES..end as u64 * INSTANCE_BYTES,
                runs: start..atlas.runs.len(),
            });
            instance_count = end;
            if !protected.is_empty() {
                let insertion = protected.partition_point(|rect| rect[0] < left);
                protected.insert(insertion, [left, top, w, h]);
            }
            let insertion = versions.partition_point(|tile| tile.rect[0] < left);
            versions.insert(
                insertion,
                TileVersion {
                    rect: [left, top, w, h],
                    version: LayerVersion::new(layer, None),
                    content,
                    unused_writes: 0,
                },
            );
            extent[0] = extent[0].max(left + w);
            extent[1] = extent[1].max(top + h);
            atlas.placements.push((index, [left, top, w, h]));
        }
        if !atlas.placements.is_empty() {
            atlas.last_used_frame = self.layer_raster_frame;
            // Independent power-of-two growth avoids resizing on small changes
            // to the packed footprint. Retain the buffers across target growth.
            let required = extent.map(u32::next_power_of_two);
            let [old_w, old_h] = atlas.target.as_ref().map_or([0, 0], |target| target.size);
            let size = [old_w.max(required[0]), old_h.max(required[1])];
            let mut preserve = reused > 0;
            let replacement = if size == [old_w, old_h] {
                if !tiles.is_empty() {
                    let room = MAX_TILES - versions.len();
                    let untouched = dormant.into_iter().filter(|tile| {
                        let [left, top, w, h] = tile.rect;
                        tiles.iter().all(|dirty| {
                            let [x, y] = dirty.origin;
                            let [width, height] = dirty.size;
                            x >= left + w || y >= top + h || x + width <= left || y + height <= top
                        })
                    });
                    let before = versions.len();
                    versions.extend(untouched.take(room).cloned().map(|mut tile| {
                        tile.unused_writes = tile.unused_writes.saturating_add(1);
                        tile
                    }));
                    preserve |= versions.len() > before;
                }
                self.layer_reuses += 1;
                None
            } else {
                let next = AtlasTarget::new(self, size);
                if reused > 0 {
                    let prior = atlas.target.as_ref().expect("committed atlas");
                    // The parent only samples the retained tiles. Move their
                    // bounding rectangle with one copy and paint new tiles below.
                    let [x, y, right, bottom] = atlas.placements[..reused].iter().fold(
                        [old_w, old_h, 0, 0],
                        |[left, top, right, bottom], &(_, [x, y, w, h])| {
                            [left.min(x), top.min(y), right.max(x + w), bottom.max(y + h)]
                        },
                    );
                    let width = right - x;
                    let height = bottom - y;
                    encoder.copy_texture_to_texture(
                        crate::texture::copy_at(&prior.texture, [x, y, 0]),
                        crate::texture::copy_at(&next.texture, [x, y, 0]),
                        crate::texture::extent_2d([width, height]),
                    );
                    self.batch_stats.layer_atlas_copied_pixels =
                        u64::from(width) * u64::from(height);
                }
                self.layer_allocations += 1;
                Some(next)
            };
            let target = replacement
                .as_ref()
                .or(atlas.target.as_ref())
                .expect("atlas target for packed tiles");
            // The atlas owns one texture. All its tiles share the same
            // binding slot in the parent pass, including after growth.
            bindings.packed_slot = Some(self.intern_frame_image(target.image.clone()));
            if !tiles.is_empty() {
                atlas.placements.sort_unstable_by_key(|(index, _)| *index);
            }
            if !tiles.is_empty() {
                // Preserve the submitted texture and its versions if this
                // encoder is discarded before the queue sees its commands.
                atlas.pending = Some(AtlasWrite {
                    replacement,
                    versions,
                });
                if let Err(error) = self.draw_atlas_tiles(encoder, &mut atlas, tiles, preserve) {
                    atlas.clear_scratch_references();
                    self.layer_atlas = Some(atlas);
                    return Err(error);
                }
            }
        }
        self.layer_atlas = (atlas.target.is_some() || atlas.pending.is_some()).then_some(atlas);
        Ok(bindings)
    }

    fn prepare_atlas_tile(
        &mut self,
        scratch: &mut PassScratch,
        layer: &crate::scene::PreparedLayer,
        size: [u32; 2],
        origin: [f32; 2],
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<()> {
        // All accepted tiles are live until the shared render pass. Hold
        // their staging in draw order until the common upload.
        std::mem::swap(&mut self.pass_scratch, scratch);
        self.layer_depth += 1;
        let result = self
            .encode_items(
                DrawSource::Prepared(&layer.scene),
                size,
                origin,
                encoder,
                false,
                false,
            )
            .map(|prepared| {
                self.pass_scratch.instances = prepared.instances;
                self.pass_scratch.scissors = prepared.scissors;
            });
        self.layer_depth -= 1;
        std::mem::swap(&mut self.pass_scratch, scratch);
        result
    }

    fn draw_atlas_tiles(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        atlas: &mut LayerAtlas,
        mut tiles: Vec<Tile>,
        preserve: bool,
    ) -> Result<()> {
        let target = atlas
            .pending
            .as_ref()
            .and_then(|write| write.replacement.as_ref())
            .or(atlas.target.as_ref())
            .expect("atlas target for packed tiles");
        let upload = Instant::now();
        let clear_start = tiles.last().unwrap().instances.end;
        let batches = if tiles.len() > 1 && clear_start != 0 {
            let enabled =
                quads::CLASSES.map(|class| self.specialized_quad_pipeline(class).is_some());
            quads::pack(&mut tiles, &atlas.scratch, &atlas.runs, enabled)
        } else {
            quads::Batches::default()
        };
        let separate = batches.end() < clear_start;
        let size = clear_start + tiles.len() as u64 * INSTANCE_BYTES * u64::from(preserve);
        let mut staging = None;
        if let Some(bytes) = wgpu::BufferSize::new(size) {
            if atlas
                .instances
                .as_ref()
                .is_none_or(|buffer| buffer.size() < size)
            {
                let capacity = (size / INSTANCE_BYTES).next_power_of_two() as usize;
                atlas.instances = Some(Self::instance_buffer(&self.device, capacity));
            }
            let instances = atlas.instances.as_ref().unwrap();
            staging = Some(
                self.queue
                    .write_buffer_with(instances, 0, bytes)
                    .ok_or(Error::Submission)?,
            );
            self.batch_stats.layer_atlas_instance_writes += 1;
        }
        for (index, (tile, scratch)) in tiles.iter().zip(&mut atlas.scratch).enumerate() {
            if let Some(staging) = &mut staging {
                if batches.tiles & (1 << index) != 0 {
                    for instance in &mut scratch.instances {
                        quads::rebase(instance, tile);
                    }
                }
                staging
                    .slice(tile.instances.start as usize..tile.instances.end as usize)
                    .copy_from_slice(bytemuck::cast_slice(&scratch.instances));
                if preserve {
                    let [x, y] = tile.origin;
                    let [w, h] = tile.size;
                    let clear = Instance {
                        rect: [x as f32, y as f32, w as f32, h as f32],
                        ..bytemuck::Zeroable::zeroed()
                    };
                    let offset = clear_start + index as u64 * INSTANCE_BYTES;
                    staging
                        .slice(offset as usize..(offset + INSTANCE_BYTES) as usize)
                        .copy_from_slice(bytemuck::bytes_of(&clear));
                }
            }
        }
        drop(staging);
        self.frame_budget.upload_bytes += size;
        if separate {
            if atlas
                .frames
                .as_ref()
                .is_none_or(|frames| frames.binds.len() < tiles.len())
            {
                atlas.frames = Some(AtlasFrames::new(self, tiles.len().next_power_of_two()));
            }
            let (uniform_bytes, uniform_writes) =
                atlas
                    .frames
                    .as_mut()
                    .unwrap()
                    .upload(&self.queue, &tiles, batches.tiles);
            self.frame_budget.upload_bytes += uniform_bytes;
            self.batch_stats.layer_atlas_uniform_writes += uniform_writes;
        }
        if preserve || batches.end() > 0 {
            let (frame, _) = atlas
                .atlas_frame
                .get_or_insert_with(|| self.new_layer_frame());
            let [w, h] = target.size;
            let mut values = [0.; 12];
            values[0] = w as f32;
            values[1] = h as f32;
            let bytes = frame.write(&self.queue, values);
            self.frame_budget.upload_bytes += bytes;
            self.batch_stats.layer_atlas_uniform_writes += u64::from(bytes != 0);
        }
        self.frame_budget.upload_ms += upload.elapsed().as_secs_f64() * 1e3;
        self.batch_stats.layer_atlas_cleared_pixels = if preserve {
            tiles
                .iter()
                .map(|tile| u64::from(tile.size[0]) * u64::from(tile.size[1]))
                .sum()
        } else {
            u64::from(target.size[0]) * u64::from(target.size[1])
        };
        let started = Instant::now();
        self.layer_depth += 1;
        let stamp = self.color_gpu_stamp();
        self.layer_depth -= 1;
        let mut draws = 0;
        let mut classes = [0; PipelineClass::COUNT];
        if atlas.runs.iter().any(|run| run.plus) {
            self.ensure_plus_pipeline();
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Plico isolated color atlas"),
            timestamp_writes: stamp.as_ref().map(|s| s.render()),
            color_attachments: &[Some(crate::pass::color_attachment(
                &target.view,
                if preserve {
                    wgpu::LoadOp::Load
                } else {
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                },
            ))],
            ..Default::default()
        });
        if preserve {
            // Dirty tiles are disjoint. Clear them together in atlas coordinates
            // before drawing any of them, leaving retained neighbors untouched.
            let (_, bind) = atlas.atlas_frame.as_ref().unwrap();
            pass.set_pipeline(&self.pipelines.clear_pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.set_vertex_buffer(
                0,
                atlas.instances.as_ref().unwrap().slice(clear_start..size),
            );
            pass.draw(0..6, 0..tiles.len() as u32);
            self.batch_stats.clears += tiles.len() as u64;
            self.batch_stats.clear_draw_calls += 1;
        }
        let mut pass_state = super::encode::DrawPassState::default();
        let tile_count = tiles.len();
        let instance_count = clear_start / INSTANCE_BYTES;
        if batches.end() > 0 {
            let (_, bind) = atlas.atlas_frame.as_ref().unwrap();
            pass.set_bind_group(0, bind, &[]);
            pass.set_bind_group(1, &self.atlas_texture.bind, &[]);
            pass.set_bind_group(2, &self.atlas_texture.bind, &[]);
            for (class, range) in quads::CLASSES.into_iter().zip(batches.ranges) {
                if range.is_empty() {
                    continue;
                }
                let count = (range.end - range.start) / INSTANCE_BYTES;
                pass.set_pipeline(self.specialized_quad_pipeline(class).unwrap());
                pass.set_vertex_buffer(0, atlas.instances.as_ref().unwrap().slice(range));
                pass.draw(0..6, 0..count as u32);
                draws += 1;
                classes[class.slot().unwrap()] += 1;
            }
        }
        if separate {
            let frames = atlas.frames.as_ref().unwrap();
            for (index, ((tile, bind), scratch)) in tiles
                .into_iter()
                .zip(&frames.binds)
                .zip(&mut atlas.scratch)
                .enumerate()
            {
                if batches.tiles & (1 << index) != 0 {
                    continue;
                }
                let [ox, oy] = tile.origin;
                let [w, h] = tile.size;
                if !tile.runs.is_empty() {
                    pass.set_viewport(ox as f32, oy as f32, w as f32, h as f32, 0., 1.);
                    pass.set_bind_group(0, bind, &[]);
                    pass.set_vertex_buffer(
                        0,
                        atlas.instances.as_ref().unwrap().slice(tile.instances),
                    );
                    std::mem::swap(&mut self.pass_scratch.images, &mut scratch.images);
                    for &run in &atlas.runs[tile.runs] {
                        self.flush_run(
                            &mut pass,
                            run,
                            &scratch.instances,
                            &scratch.scissors,
                            None,
                            &[[0, 0, w, h]],
                            &mut pass_state,
                            tile.origin,
                            &mut draws,
                            &mut classes,
                        );
                    }
                    std::mem::swap(&mut self.pass_scratch.images, &mut scratch.images);
                }
            }
        }
        self.batch_stats.instances += instance_count;
        self.frame_budget.instances += instance_count;
        self.batch_stats.passes += 1;
        self.batch_stats.layer_color_passes += 1;
        self.batch_stats.layer_atlas_content_draws += draws;
        self.batch_stats.draw_calls += draws;
        self.frame_budget.draw_calls += draws;
        drop(pass);
        // The binding cache compares addresses. Keep each tile's resources
        // alive through the pass, then release the occupied scratch slots.
        for scratch in atlas.scratch.iter_mut().take(tile_count) {
            scratch.clear_references();
        }
        self.frame_budget.encode_ms += started.elapsed().as_secs_f64() * 1e3;
        self.batch_stats.plain_draw_calls += classes[PipelineClass::Plain.slot().unwrap()];
        self.batch_stats.fill_draw_calls += classes[PipelineClass::Fill.slot().unwrap()]
            + classes[PipelineClass::Contour.slot().unwrap()];
        self.batch_stats.shadow_draw_calls += classes[PipelineClass::Shadow.slot().unwrap()];
        self.batch_stats.glyph_draw_calls += classes[PipelineClass::Glyph.slot().unwrap()];
        self.batch_stats.color_glyph_draw_calls +=
            classes[PipelineClass::ColorGlyph.slot().unwrap()];
        self.batch_stats.image_draw_calls += classes[PipelineClass::Image.slot().unwrap()]
            + classes[PipelineClass::PathGradient.slot().unwrap()];
        Ok(())
    }
}
