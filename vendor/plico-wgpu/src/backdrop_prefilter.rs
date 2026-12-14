//! Transient backdrop area pyramid. Render passes also work without compute.

use crate::bindings;
pub(crate) enum Prefilter {
    Compute(crate::mipmap::MipGenerator),
    Render {
        pipeline: wgpu::RenderPipeline,
        layout: wgpu::BindGroupLayout,
    },
}
impl Prefilter {
    pub fn new(device: &wgpu::Device) -> Self {
        if crate::mipmap::MipGenerator::supported(device) {
            return Self::Compute(crate::mipmap::MipGenerator::new(device));
        }
        Self::new_render(device)
    }

    fn new_render(device: &wgpu::Device) -> Self {
        let layout = bindings::layout(
            device,
            Some("Plico backdrop prefilter"),
            [(
                wgpu::ShaderStages::FRAGMENT,
                bindings::sampled(wgpu::TextureViewDimension::D2, false),
            )],
        );
        let shader = crate::pipeline::shader_module(
            device,
            "backdrop area prefilter",
            concat!(
                include_str!("fullscreen_vertex.wgsl"),
                include_str!("backdrop_prefilter.wgsl"),
                include_str!("prefilter_area.wgsl")
            )
            .into(),
        );
        let pipeline_layout = crate::pipeline::layout(device, None, &[Some(&layout)]);
        let pipeline = crate::pipeline::fullscreen_color(
            device,
            "Plico backdrop area prefilter",
            &pipeline_layout,
            &shader,
            (wgpu::TextureFormat::Rgba8Unorm, None),
            ("vs", "fs"),
            &[],
        );
        Self::Render { pipeline, layout }
    }
    pub fn encode(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        snapshot: &mut crate::backdrop_pool::Entry,
    ) {
        let (pipeline, layout) = match self {
            Self::Compute(generator) => {
                generator.encode_cached(
                    device,
                    encoder,
                    &snapshot.texture,
                    &mut snapshot.mip_bindings,
                );
                return;
            }
            Self::Render { pipeline, layout } => (pipeline, layout),
        };
        if snapshot.mip_bindings.is_empty() {
            let mut source = crate::mipmap::mip_view(&snapshot.texture, 0, None);
            for level in 1..snapshot.texture.mip_level_count() {
                snapshot.mip_bindings.push(bindings::group(
                    device,
                    Some("Plico backdrop prefilter step"),
                    layout,
                    [wgpu::BindingResource::TextureView(&source)],
                ));
                let destination = crate::mipmap::mip_view(&snapshot.texture, level, None);
                source = destination.clone();
                snapshot.mip_render_targets.push(destination);
            }
        }
        for (destination, bind) in snapshot
            .mip_render_targets
            .iter()
            .zip(&snapshot.mip_bindings)
        {
            let mut pass = crate::pass::color(
                encoder,
                Some("Plico backdrop prefilter step"),
                destination,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}
pub(crate) fn levels(width: u32, height: u32, max_sigma: Option<f32>) -> u32 {
    max_sigma.map_or(1, |sigma| {
        let requested = sigma.max(1.).log2().ceil() as u32;
        requested.min(width.max(height).ilog2()) + 1
    })
}
pub(crate) fn bytes(width: u32, height: u32, levels: u32) -> u64 {
    (0..levels)
        .map(|level| u64::from((width >> level).max(1)) * u64::from((height >> level).max(1)) * 4)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn render_prefilter_reuses_views_and_bindings_until_snapshot_replacement() {
        use crate::backdrop_pool::{Kind, Pool};

        let instance = wgpu::Instance::new(crate::instance_descriptor());
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let prefilter = Prefilter::new_render(&device);
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut pool = Pool::default();
        let mut render = |size| {
            pool.prepare_frame(&Default::default(), &mut Vec::new());
            pool.start_encoding();
            let snapshot = pool.acquire(&device, size, 1, 3, Kind::Single);
            if snapshot.mip_bindings.is_empty() {
                // Exercise the render path even when the adapter supports compute.
                snapshot.texture = crate::texture::create_2d(
                    &device,
                    None,
                    crate::texture::extent_2d(size),
                    3,
                    wgpu::TextureFormat::Rgba8Unorm,
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
                );
            }
            let mut encoder = device.create_command_encoder(&Default::default());
            prefilter.encode(&device, &mut encoder, snapshot);
            queue.submit([encoder.finish()]);
            (
                snapshot.mip_render_targets.clone(),
                snapshot.mip_bindings.clone(),
            )
        };
        let first = render([16, 16]);
        assert_eq!(first.0.len(), 2);
        assert_eq!(render([16, 16]), first);
        assert_ne!(render([32, 16]), first);
        assert!(pollster::block_on(scope.pop()).is_none());
    }

    #[test]
    fn level_count_follows_sigma_and_payload_is_bounded_for_odd_and_thin_regions() {
        assert_eq!(levels(2048, 1024, None), 1);
        assert_eq!(levels(2048, 1024, Some(0.)), 1);
        assert_eq!(levels(2048, 1024, Some(1.)), 1);
        assert_eq!(levels(2048, 1024, Some(8.)), 4);
        assert_eq!(levels(2048, 1024, Some(12.)), 5);
        assert_eq!(levels(1, 1, Some(128.)), 1);
        for width in [1, 3, 127, 2048] {
            for height in [1, 3, 95, 1024] {
                let count = levels(width, height, Some(128.));
                assert!(bytes(width, height, count) <= u64::from(width) * u64::from(height) * 8);
            }
        }
    }
}
