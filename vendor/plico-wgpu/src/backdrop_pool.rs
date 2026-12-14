//! Frame-local ownership and cross-frame reuse for backdrop snapshots.
//!
//! A texture already used by this frame cannot be overwritten: a later effect
//! may still sample it. The next frame may reuse it because queue submissions
//! execute in order, including the copy/prefilter work that overwrites it.

use crate::backdrop_gaussian::ReadKey;
use plico_renderer::ShaderEffectId;
use rustc_hash::FxHashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Single,
    Array,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SnapshotKey {
    effect: ShaderEffectId,
    command: usize,
    region: [u32; 4],
    levels: u32,
}

impl SnapshotKey {
    pub fn from_read(effect: ShaderEffectId, read: Option<ReadKey>, levels: u32) -> Option<Self> {
        let read = read?;
        Some(Self {
            effect,
            command: read.command,
            region: read.capture_region,
            levels,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    width: u32,
    height: u32,
    layers: u32,
    levels: u32,
    kind: Kind,
}

impl Key {
    fn bytes(self) -> u64 {
        let mut width = self.width;
        let mut height = self.height;
        let mut pixels = 0_u64;
        for _ in 0..self.levels {
            pixels = pixels
                .saturating_add(u64::from(width) * u64::from(height) * u64::from(self.layers));
            width = (width / 2).max(1);
            height = (height / 2).max(1);
        }
        pixels.saturating_mul(4)
    }
}

pub(crate) struct Entry {
    pub texture: wgpu::Texture,
    pub mip_bindings: Vec<wgpu::BindGroup>,
    pub mip_render_targets: Vec<wgpu::TextureView>,
    views: Vec<Option<(u32, wgpu::TextureView)>>,
    snapshots: Vec<SnapshotKey>,
    key: Key,
    used: bool,
}

impl Entry {
    fn matches_reads(
        &self,
        reads: &rustc_hash::FxHashMap<ShaderEffectId, Option<ReadKey>>,
    ) -> bool {
        self.snapshots.iter().all(|key| {
            reads
                .get(&key.effect)
                .copied()
                .flatten()
                .is_some_and(|read| {
                    read.command == key.command
                        && read.unchanged_region == Some(key.region)
                        && read.sampling.levels(key.region) == key.levels
                })
        })
    }

    pub fn retain_snapshots(&mut self, keys: impl Iterator<Item = Option<SnapshotKey>>) {
        self.snapshots.clear();
        self.snapshots.extend(keys.flatten());
        // One live reader must not pin an entire array full of stale inputs.
        if self.snapshots.len() != self.key.layers as usize {
            self.snapshots.clear();
        }
    }

    pub fn sampled_view(&mut self, layer: usize, levels: u32) -> wgpu::TextureView {
        let slot = &mut self.views[layer];
        if let Some((cached_levels, view)) = slot
            && *cached_levels == levels
        {
            return view.clone();
        }
        let view = self.texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2),
            base_array_layer: layer as u32,
            array_layer_count: Some(1),
            mip_level_count: Some(levels),
            ..Default::default()
        });
        *slot = Some((levels, view.clone()));
        view
    }
}

#[derive(Default)]
pub(crate) struct Pool {
    entries: Vec<Entry>,
    // Command indices are unique among the readers validated for this frame.
    carried: FxHashMap<usize, (usize, usize)>,
    allocations: u64,
    reuses: u64,
    committed: bool,
}

impl Pool {
    pub fn prepare_frame(
        &mut self,
        reads: &rustc_hash::FxHashMap<ShaderEffectId, Option<ReadKey>>,
        retained: &mut Vec<usize>,
    ) {
        self.carried.clear();
        for (index, entry) in self.entries.iter_mut().enumerate() {
            // Every array layer must retain an unchanged input.
            if !self.committed || !entry.matches_reads(reads) {
                entry.snapshots.clear();
            }
            entry.used = false;
            for (layer, snapshot) in entry.snapshots.iter().enumerate() {
                self.carried
                    .entry(snapshot.command)
                    .or_insert((index, layer));
                if reads[&snapshot.effect].is_some_and(|read| read.sampling.gaussian.is_none()) {
                    retained.push(snapshot.command);
                }
            }
        }
    }

    pub fn start_encoding(&mut self) {
        // Planning an idle frame does not make old captures unsubmitted.
        self.committed = false;
    }

    pub fn commit_frame(&mut self) {
        self.committed = true;
    }

    pub fn discard_frame(&mut self) {
        for entry in &mut self.entries {
            entry.snapshots.clear();
        }
        self.carried.clear();
        self.committed = false;
    }

    fn snapshot_index(&self, key: SnapshotKey) -> Option<(usize, usize)> {
        let &(index, layer) = self.carried.get(&key.command)?;
        (self.entries[index].snapshots[layer] == key).then_some((index, layer))
    }

    pub fn has_snapshot(&self, key: SnapshotKey) -> bool {
        self.snapshot_index(key).is_some()
    }

    pub fn reuse_snapshot(&mut self, key: SnapshotKey) -> Option<wgpu::TextureView> {
        let (index, layer) = self.snapshot_index(key)?;
        let entry = &mut self.entries[index];
        entry.used = true;
        self.reuses += 1;
        Some(entry.sampled_view(layer, key.levels))
    }

    pub fn acquire(
        &mut self,
        device: &wgpu::Device,
        size: [u32; 2],
        layers: u32,
        levels: u32,
        kind: Kind,
    ) -> &mut Entry {
        let key = Key {
            width: size[0],
            height: size[1],
            layers,
            levels,
            kind,
        };
        if let Some(index) = self
            .entries
            .iter()
            .position(|entry| !entry.used && entry.snapshots.is_empty() && entry.key == key)
        {
            let entry = &mut self.entries[index];
            entry.used = true;
            self.reuses += 1;
            return entry;
        }

        let entry = Entry {
            texture: Self::allocate(device, key),
            mip_bindings: Vec::new(),
            mip_render_targets: Vec::new(),
            views: vec![None; layers as usize],
            snapshots: Vec::new(),
            key,
            used: true,
        };
        self.allocations += 1;
        let index = if let Some(index) = self
            .entries
            .iter()
            .position(|entry| !entry.used && entry.snapshots.is_empty())
        {
            self.entries[index] = entry;
            index
        } else {
            self.entries.push(entry);
            self.entries.len() - 1
        };
        &mut self.entries[index]
    }

    fn allocate(device: &wgpu::Device, key: Key) -> wgpu::Texture {
        let usage = wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | match key.kind {
                Kind::Single
                    if key.levels > 1 && crate::mipmap::MipGenerator::supported(device) =>
                {
                    wgpu::TextureUsages::STORAGE_BINDING
                }
                Kind::Single => wgpu::TextureUsages::RENDER_ATTACHMENT,
                Kind::Array => wgpu::TextureUsages::STORAGE_BINDING,
            };
        crate::texture::create_2d(
            device,
            Some(match key.kind {
                Kind::Single => "Plico pooled backdrop snapshot",
                Kind::Array => "Plico pooled backdrop snapshot array",
            }),
            wgpu::Extent3d {
                width: key.width,
                height: key.height,
                depth_or_array_layers: key.layers,
            },
            key.levels,
            wgpu::TextureFormat::Rgba8Unorm,
            usage,
        )
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.carried.clear();
        self.committed = false;
    }

    pub fn stats(&self) -> (usize, u64, u64, u64) {
        (
            self.entries.len(),
            self.entries.iter().map(|entry| entry.key.bytes()).sum(),
            self.allocations,
            self.reuses,
        )
    }
}
