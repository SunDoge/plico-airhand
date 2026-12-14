use super::{FrameUniform, Renderer, Tile};
use crate::bindings;

/// Fixed buffer ranges keep frame bindings compatible with every quad pipeline.
pub(super) struct AtlasFrames {
    buffer: wgpu::Buffer,
    stride: usize,
    contents: Vec<u8>,
    pub(super) binds: Vec<wgpu::BindGroup>,
}

impl AtlasFrames {
    pub(super) fn new(renderer: &Renderer, count: usize) -> Self {
        let device = &renderer.device;
        let alignment = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(16);
        let stride = FrameUniform::SIZE.next_multiple_of(alignment);
        let size = stride * (count as u64 - 1) + FrameUniform::SIZE;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Plico isolated atlas frames"),
            size,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let binds = (0..count)
            .map(|index| {
                bindings::group(
                    device,
                    Some("Plico isolated atlas frame bind"),
                    &renderer.pipelines.frame_layout,
                    [wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &buffer,
                        offset: stride * index as u64,
                        size: wgpu::BufferSize::new(FrameUniform::SIZE),
                    })],
                )
            })
            .collect();
        Self {
            buffer,
            stride: stride as usize,
            contents: vec![0; size as usize],
            binds,
        }
    }

    pub(super) fn bytes(&self) -> u64 {
        self.buffer.size()
    }

    pub(super) fn staging_bytes(&self) -> usize {
        self.contents.capacity()
    }

    pub(super) fn upload(&mut self, queue: &wgpu::Queue, tiles: &[Tile], batch: u64) -> (u64, u64) {
        let mut writes = 0;
        let mut bytes = 0;
        let mut write = |start, end, contents: &[u8]| {
            queue.write_buffer(&self.buffer, start as u64, &contents[start..end]);
            bytes += (end - start) as u64;
            writes += 1;
        };
        let mut start = None;
        let mut end = 0;
        for (index, tile) in tiles.iter().enumerate() {
            if batch & (1 << index) != 0 {
                // Unbound slots can be included between dirty ranges.
                continue;
            }
            let offset = index * self.stride;
            let limit = offset + FrameUniform::SIZE as usize;
            let slot = &mut self.contents[offset..limit];
            let values = tile.frame_uniform();
            let values = bytemuck::bytes_of(&values);
            if slot != values {
                slot.copy_from_slice(values);
                start.get_or_insert(offset);
                end = limit;
            } else if let Some(start) = start.take() {
                write(start, end, &self.contents);
            }
        }
        if let Some(start) = start {
            write(start, end, &self.contents);
        }
        (bytes, writes)
    }
}
