//! Replace final backdrop pixels while retaining ancestor rectangle/mask coverage.
//! SrcOver is unsuitable here: the effect already contains its sampled backdrop.

use crate::bindings;
pub(crate) const COMPOSITE_BYTES: u64 = 80;

#[derive(Default)]
pub(crate) struct Compositor {
    layout: Option<wgpu::BindGroupLayout>,
    pipeline: Option<wgpu::RenderPipeline>,
    uniforms: Vec<wgpu::Buffer>,
    used: usize,
    allocations: u64,
    reuses: u64,
}
impl Compositor {
    /// The two-texture compositor is only required by isolated atomic layers.
    /// Ordinary backdrop effects use the fused shader path and must not compile
    /// this legacy-shaped pipeline during their first frame.
    pub fn prepare_pipeline(&mut self, device: &wgpu::Device, mask_layout: &wgpu::BindGroupLayout) {
        if self.pipeline.is_some() {
            return;
        }
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let texture = bindings::sampled(wgpu::TextureViewDimension::D2, false);
        let layout = bindings::layout(
            device,
            Some("backdrop composite"),
            [
                (fragment, texture),
                (fragment, texture),
                (fragment, bindings::UNIFORM),
            ],
        );
        let shader = crate::pipeline::shader_module(
            device,
            "clipped backdrop composite",
            concat!(
                include_str!("shape_coverage.wgsl"),
                include_str!("clip_mask.wgsl"),
                include_str!("backdrop_coverage.wgsl"),
                include_str!("fullscreen_vertex.wgsl"),
                include_str!("backdrop_composite.wgsl")
            )
            .into(),
        );
        let pipeline_layout =
            crate::pipeline::layout(device, None, &[Some(&layout), Some(mask_layout)]);
        let pipeline = crate::pipeline::fullscreen_color(
            device,
            "clipped backdrop composite",
            &pipeline_layout,
            &shader,
            (wgpu::TextureFormat::Rgba8Unorm, None),
            ("vs", "fs"),
            &[],
        );
        self.layout = Some(layout);
        self.pipeline = Some(pipeline);
    }

    pub fn begin_frame(&mut self) {
        self.used = 0;
    }

    pub fn prepare_uniforms(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        data: [[f32; 4]; 4],
        mix: [f32; 4],
    ) -> wgpu::Buffer {
        let buffer = if let Some(buffer) = self.uniforms.get(self.used) {
            self.reuses += 1;
            buffer.clone()
        } else {
            self.allocations += 1;
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Plico backdrop draw uniforms"),
                size: COMPOSITE_BYTES,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.uniforms.push(buffer.clone());
            buffer
        };
        self.used += 1;
        queue.write_buffer(
            &buffer,
            0,
            bytemuck::cast_slice(&[data[0], data[1], data[2], data[3], mix]),
        );
        buffer
    }

    pub fn bind(
        &self,
        device: &wgpu::Device,
        output: &wgpu::TextureView,
        backdrop: &wgpu::TextureView,
        mask: &wgpu::BindGroup,
        uniforms: &wgpu::Buffer,
        pass: &mut wgpu::RenderPass<'_>,
    ) {
        let bind = bindings::group(
            device,
            None,
            self.layout
                .as_ref()
                .expect("composite pipeline prepared before encoding"),
            [
                wgpu::BindingResource::TextureView(output),
                wgpu::BindingResource::TextureView(backdrop),
                uniforms.as_entire_binding(),
            ],
        );
        pass.set_pipeline(
            self.pipeline
                .as_ref()
                .expect("composite pipeline prepared before encoding"),
        );
        pass.set_bind_group(0, &bind, &[]);
        pass.set_bind_group(1, mask, &[]);
    }

    pub fn clear_uniforms(&mut self) {
        self.uniforms.clear();
        self.used = 0;
    }

    pub fn uniform_stats(&self) -> (usize, u64, u64) {
        (self.uniforms.len(), self.allocations, self.reuses)
    }
}
