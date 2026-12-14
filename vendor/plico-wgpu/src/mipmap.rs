//! Single-source GPU mip generation, encoded before image sampling.

use crate::bindings;
pub(crate) struct MipGenerator<const ARRAY: bool = false> {
    pipeline: wgpu::ComputePipeline,
}
impl MipGenerator {
    pub fn supported(device: &wgpu::Device) -> bool {
        let limits = device.limits();
        limits.max_storage_textures_per_shader_stage > 0
            && limits.max_compute_invocations_per_workgroup >= 64
            && limits.max_compute_workgroup_size_x >= 8
            && limits.max_compute_workgroup_size_y >= 8
    }
    pub fn encode(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
    ) {
        self.encode_cached(device, encoder, texture, &mut Vec::new());
    }
}

impl<const ARRAY: bool> MipGenerator<ARRAY> {
    pub fn new(device: &wgpu::Device) -> Self {
        let (shader_label, label, source) = if ARRAY {
            (
                "batched backdrop prefilter",
                "Plico batched backdrop prefilter",
                concat!(
                    include_str!("backdrop_batch.wgsl"),
                    include_str!("prefilter_area.wgsl")
                ),
            )
        } else {
            (
                "Plico image mip prefilter",
                "Plico image mip prefilter",
                concat!(
                    include_str!("mipmap.wgsl"),
                    include_str!("prefilter_area.wgsl")
                ),
            )
        };
        let module = crate::pipeline::shader_module(device, shader_label, source.into());
        Self {
            pipeline: crate::pipeline::compute(device, label, &module, &[]),
        }
    }

    /// The step bindings belong to the texture and must be dropped with it.
    #[tracing::instrument(
        level = "debug", target = "plico::perf", name = "wgpu.generate_mips",
        skip_all, fields(width = texture.width(), height = texture.height(), levels = texture.mip_level_count())
    )]
    pub(super) fn encode_cached(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        steps: &mut Vec<wgpu::BindGroup>,
    ) {
        if texture.mip_level_count() <= 1 {
            return;
        }
        let (dimension, layers, pass_label, step_label) = if ARRAY {
            (
                Some(wgpu::TextureViewDimension::D2Array),
                texture.depth_or_array_layers(),
                "batched backdrop mip",
                "batched backdrop mip",
            )
        } else {
            (None, 1, "Plico mip pyramid", "Plico image mip step")
        };
        if steps.is_empty() {
            let layout = self.pipeline.get_bind_group_layout(0);
            let mut input = mip_view(texture, 0, dimension);
            for level in 1..texture.mip_level_count() {
                let output = mip_view(texture, level, dimension);
                steps.push(bindings::group(
                    device,
                    Some(step_label),
                    &layout,
                    [
                        wgpu::BindingResource::TextureView(&input),
                        wgpu::BindingResource::TextureView(&output),
                    ],
                ));
                input = output;
            }
        }
        // wgpu transitions each dispatch's subresources before the next
        // level samples the previous one's storage writes.
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(pass_label),
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        for (level, bind) in (1..).zip(steps.iter()) {
            pass.set_bind_group(0, bind, &[]);
            pass.dispatch_workgroups(
                (texture.width() >> level).max(1).div_ceil(8),
                (texture.height() >> level).max(1).div_ceil(8),
                layers,
            );
        }
    }
}

pub(super) fn mip_view(
    texture: &wgpu::Texture,
    level: u32,
    dimension: Option<wgpu::TextureViewDimension>,
) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension,
        base_mip_level: level,
        mip_level_count: Some(1),
        ..Default::default()
    })
}
