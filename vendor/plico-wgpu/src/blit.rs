use crate::bindings;
use std::cell::OnceCell;
use wgpu::TextureFormat;

#[derive(Default)]
pub(crate) struct BlitPipelines {
    layout: OnceCell<wgpu::BindGroupLayout>,
    formats: [OnceCell<wgpu::RenderPipeline>; 4],
}

impl BlitPipelines {
    pub fn blitter(&self, device: &wgpu::Device, format: TextureFormat) -> Option<Blitter> {
        let slot = match format {
            TextureFormat::Rgba8Unorm => 0,
            TextureFormat::Rgba8UnormSrgb => 1,
            TextureFormat::Bgra8Unorm => 2,
            TextureFormat::Bgra8UnormSrgb => 3,
            _ => return None,
        };
        let layout = self.layout.get_or_init(|| {
            bindings::layout(
                device,
                Some("Plico frame copy"),
                [(
                    wgpu::ShaderStages::FRAGMENT,
                    bindings::sampled(wgpu::TextureViewDimension::D2, false),
                )],
            )
        });
        let pipeline =
            self.formats[slot].get_or_init(|| Self::compile_pipeline(device, layout, format));
        Some(Blitter {
            format,
            layout: layout.clone(),
            pipeline: pipeline.clone(),
            source: None,
        })
    }

    fn compile_pipeline(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        format: TextureFormat,
    ) -> wgpu::RenderPipeline {
        let shader = crate::pipeline::shader_module(
            device,
            "pixel-exact frame copy",
            format!(
                "const TARGET_SRGB:bool={};\n{}",
                format.remove_srgb_suffix() != format,
                include_str!("blit.wgsl")
            )
            .into(),
        );
        let pipeline_layout = crate::pipeline::layout(device, None, &[Some(layout)]);
        crate::pipeline::fullscreen_color(
            device,
            "Plico present",
            &pipeline_layout,
            &shader,
            (format, None),
            ("vs", "fs"),
            &[],
        )
    }
}

pub(crate) struct Blitter {
    pub format: wgpu::TextureFormat,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    source: Option<(wgpu::TextureView, wgpu::BindGroup)>,
}
impl Blitter {
    pub fn clear_source(&mut self) {
        self.source = None;
    }
    pub fn encode(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::TextureView,
        destination: &wgpu::TextureView,
    ) {
        let mut pass = crate::pass::color(
            encoder,
            Some("Plico window composite"),
            destination,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        self.bind_source(device, &mut pass, source);
        pass.draw(0..3, 0..1);
    }
    pub(crate) fn bind_source(
        &mut self,
        device: &wgpu::Device,
        pass: &mut wgpu::RenderPass<'_>,
        source: &wgpu::TextureView,
    ) {
        if self.source.as_ref().is_none_or(|(view, _)| view != source) {
            let bind = bindings::group(
                device,
                None,
                &self.layout,
                [wgpu::BindingResource::TextureView(source)],
            );
            // One source only: replacing a target releases the old view/binding.
            self.source = Some((source.clone(), bind));
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.source.as_ref().unwrap().1, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn present_pipeline_is_reused_only_within_its_cache() {
        let renderer = pollster::block_on(crate::Renderer::new()).unwrap();
        let device = renderer.external_gpu_context().device;
        let shared = BlitPipelines::default();
        let formats = [
            TextureFormat::Rgba8Unorm,
            TextureFormat::Rgba8UnormSrgb,
            TextureFormat::Bgra8Unorm,
            TextureFormat::Bgra8UnormSrgb,
        ];
        let cached = formats.map(|format| shared.blitter(&device, format).unwrap());
        assert!(
            shared
                .blitter(&device, TextureFormat::Rgba16Float)
                .is_none()
        );
        for (format, reference) in formats.into_iter().zip(cached) {
            let independent = BlitPipelines::default();
            let cold = independent.blitter(&device, format).unwrap();
            let warm = shared.blitter(&device, format).unwrap();
            assert!(cold.pipeline != reference.pipeline);
            assert!(warm.pipeline == reference.pipeline);
            assert!(cold.source.is_none() && warm.source.is_none());
        }
    }
}
