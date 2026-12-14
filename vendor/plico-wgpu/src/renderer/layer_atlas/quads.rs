use super::{Instance, PassScratch, PipelineClass, RunFlush, Tile};
use std::ops::Range;

pub(super) const CLASSES: [PipelineClass; 2] = [PipelineClass::Plain, PipelineClass::Fill];

#[derive(Default)]
pub(super) struct Batches {
    pub(super) tiles: u64,
    pub(super) ranges: [Range<u64>; 2],
}

impl Batches {
    pub(super) fn end(&self) -> u64 {
        self.ranges[1].end
    }
}

fn integral(bounds: &[f32]) -> bool {
    bounds.iter().all(|v| v.abs() <= 65536. && v.fract() == 0.)
}

fn clip_fits(instance: &Instance, tile: &Tile) -> bool {
    if instance.clip_params[0] <= 1. {
        return true;
    }
    // A rounded clip cannot be intersected with a tile by shrinking its
    // rectangle, since that would move its corner arc.
    let [x, y, w, h] = instance.clip;
    let [left, top] = tile.world_origin;
    instance.clip_params[0] == 2.
        && x >= left
        && y >= top
        && x + w <= left + tile.size[0] as f32
        && y + h <= top + tile.size[1] as f32
}

fn eligible(
    tile: &Tile,
    scratch: &PassScratch,
    runs: &[RunFlush],
    enabled: [bool; 2],
) -> Option<usize> {
    let [run] = &runs[tile.runs.clone()] else {
        return None;
    };
    let class = match run.class {
        PipelineClass::Plain => 0,
        PipelineClass::Fill => 1,
        _ => return None,
    };
    (enabled[class]
        && !run.erase
        && run.scissor.is_none()
        && integral(&tile.world_origin)
        && scratch.instances.iter().all(|instance| {
            instance.uv == [0.; 4]
                && instance.clip_params[2] == 0.
                && integral(&instance.rect)
                && integral(&instance.clip)
                && clip_fits(instance, tile)
        }))
    .then_some(class)
}

/// Pack the eligible instances before the other tile ranges. Tile scissors
/// are disjoint in atlas space, so keeping order within each tile is enough.
pub(super) fn pack(
    tiles: &mut [Tile],
    scratch: &[PassScratch],
    runs: &[RunFlush],
    enabled: [bool; 2],
) -> Batches {
    let mut masks = [0_u64; 2];
    let mut bytes = [0; 2];
    for (index, (tile, scratch)) in tiles.iter().zip(scratch).enumerate() {
        if let Some(class) = eligible(tile, scratch, runs, enabled) {
            masks[class] |= 1 << index;
            bytes[class] += tile.instances.end - tile.instances.start;
        }
    }
    for (mask, bytes) in masks.iter_mut().zip(&mut bytes) {
        if mask.count_ones() < 2 {
            *mask = 0;
            *bytes = 0;
        }
    }
    let mask = masks[0] | masks[1];
    let batch_end = bytes[0] + bytes[1];
    let count = mask.count_ones() as usize;
    if count > 0 && (count < tiles.len() || masks.iter().all(|mask| *mask != 0)) {
        let mut offsets = [0, bytes[0], batch_end];
        for (index, tile) in tiles.iter_mut().enumerate() {
            let class = masks
                .iter()
                .position(|mask| mask & (1 << index) != 0)
                .unwrap_or(2);
            let offset = &mut offsets[class];
            let end = *offset + tile.instances.end - tile.instances.start;
            tile.instances = *offset..end;
            *offset = end;
        }
    }
    Batches {
        tiles: mask,
        ranges: [0..bytes[0], bytes[0]..batch_end],
    }
}

/// Convert the tile scissor and the hard clip to one atlas-space clip. Keep
/// the shape's rectangle and its antialiasing geometry separate from that clip.
pub(super) fn rebase(instance: &mut Instance, tile: &Tile) {
    let [world_x, world_y] = tile.world_origin;
    let [atlas_x, atlas_y] = tile.origin.map(|v| v as f32);
    let dx = atlas_x - world_x;
    let dy = atlas_y - world_y;
    instance.rect[0] += dx;
    instance.rect[1] += dy;
    if instance.clip_params[0] == 2. {
        instance.clip[0] += dx;
        instance.clip[1] += dy;
        return;
    }
    let [width, height] = tile.size.map(|v| v as f32);
    let [x, y, w, h] = if instance.clip_params[0] < 0. {
        [world_x, world_y, width, height]
    } else {
        instance.clip
    };
    let left = x.max(world_x);
    let top = y.max(world_y);
    let right = (x + w).min(world_x + width);
    let bottom = (y + h).min(world_y + height);
    // An integral rectangular clip is already either fully covered or
    // uncovered at every pixel center, including when AA was enabled.
    instance.clip_params[0] = 0.;
    instance.clip = [
        left + dx,
        top + dy,
        (right - left).max(0.),
        (bottom - top).max(0.),
    ];
}
