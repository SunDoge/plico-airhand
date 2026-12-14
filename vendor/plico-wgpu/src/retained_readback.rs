use crate::{
    PollSnafu, Result,
    readback::{self, Layout},
};
use snafu::ResultExt;

/// A submitted copy of a retained window frame. Reading it may block on the
/// GPU, so wait on a worker. After reading, recycle it on the same window.
pub struct RetainedFrameReadback {
    device: wgpu::Device,
    buffer: wgpu::Buffer,
    submission: wgpu::SubmissionIndex,
    layout: Layout,
}

impl RetainedFrameReadback {
    pub(crate) fn copy(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        size: [u32; 2],
        pitch: u32,
        reuse: Option<Self>,
    ) -> Option<Self> {
        let layout = Layout { size, pitch };
        let buffer = reuse
            .filter(|previous| {
                previous.device == *device && previous.buffer.size() >= layout.bytes()
            })
            .map_or_else(
                || layout.allocate(device, "Plico window recording readback"),
                |previous| previous.buffer,
            );
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Plico window recording copy"),
        });
        layout.copy(&mut encoder, texture, &buffer);
        let submission = queue.submit([encoder.finish()])?;
        Some(Self {
            device: device.clone(),
            buffer,
            submission,
            layout,
        })
    }

    /// Physical dimensions of the copied frame.
    pub fn size(&self) -> [u32; 2] {
        self.layout.size
    }

    /// Wait for the copy and retrieve tightly packed premultiplied RGBA bytes.
    pub fn read(&self) -> Result<Vec<u8>> {
        let mapped = self.layout.map(&self.buffer);
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(self.submission.clone()),
                timeout: Some(std::time::Duration::from_secs(5)),
            })
            .context(PollSnafu)?;
        mapped
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(readback::failed)?
            .map_err(readback::failed)?;
        self.layout.pixels(&self.buffer)
    }
}
