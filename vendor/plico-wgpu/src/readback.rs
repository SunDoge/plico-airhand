//! Copy and map row-aligned RGBA8 data for offscreen rendering and recording.
use crate::{Error, Result, texture};

#[derive(Clone, Copy)]
pub(crate) struct Layout {
    pub size: [u32; 2],
    pub pitch: u32,
}

impl Layout {
    pub fn bytes(self) -> u64 {
        u64::from(self.pitch) * u64::from(self.size[1])
    }

    pub fn allocate(self, device: &wgpu::Device, label: &str) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: self.bytes(),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    pub fn copy(
        self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Texture,
        buffer: &wgpu::Buffer,
    ) {
        encoder.copy_texture_to_buffer(
            source.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.pitch),
                    rows_per_image: Some(self.size[1]),
                },
            },
            texture::extent_2d(self.size),
        );
    }

    pub fn map(
        self,
        buffer: &wgpu::Buffer,
    ) -> std::sync::mpsc::Receiver<std::result::Result<(), wgpu::BufferAsyncError>> {
        let (tx, rx) = std::sync::mpsc::channel();
        buffer
            .slice(..self.bytes())
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = tx.send(result);
            });
        rx
    }

    pub fn pixels(self, buffer: &wgpu::Buffer) -> Result<Vec<u8>> {
        let [width, height] = self.size;
        let data = buffer
            .slice(..self.bytes())
            .get_mapped_range()
            .map_err(failed)?;
        let row_bytes = width as usize * 4;
        let mut pixels = Vec::with_capacity(row_bytes * height as usize);
        for row in data.chunks_exact(self.pitch as usize) {
            pixels.extend_from_slice(&row[..row_bytes]);
        }
        drop(data);
        buffer.unmap();
        Ok(pixels)
    }
}

pub(crate) fn failed(error: impl ToString) -> Error {
    Error::Readback {
        message: error.to_string(),
    }
}
