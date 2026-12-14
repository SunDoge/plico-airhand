use crate::bindings;

pub(crate) const fn extent_2d([width, height]: [u32; 2]) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

/// Address a texel or array layer of the base mip.
pub(crate) fn copy_at(
    texture: &wgpu::Texture,
    [x, y, z]: [u32; 3],
) -> wgpu::TexelCopyTextureInfo<'_> {
    wgpu::TexelCopyTextureInfo {
        origin: wgpu::Origin3d { x, y, z },
        ..texture.as_image_copy()
    }
}

/// Allocate a single-sampled 2D texture or array with its native view format.
#[inline]
pub(crate) fn create_2d(
    device: &wgpu::Device,
    label: Option<&str>,
    size: wgpu::Extent3d,
    mip_level_count: u32,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label,
        size,
        mip_level_count,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        #[cfg(not(plico_wgpu_30))]
        texture_binding_view_dimension: None,
        format,
        usage,
        view_formats: &[],
    })
}

/// One atlas binding shared by every instance. A 1px dummy costs little when no
/// text is drawn. Replacing the binding does not require recompiling pipelines.
pub(crate) struct AtlasTexture {
    pub layout: wgpu::BindGroupLayout,
    pub bind: wgpu::BindGroup,
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    pub texture: wgpu::Texture,
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    pub side: u32,
}
impl AtlasTexture {
    pub fn binding_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
        bindings::layout(
            device,
            Some("Plico glyph atlas layout"),
            [
                (
                    wgpu::ShaderStages::FRAGMENT,
                    bindings::sampled(wgpu::TextureViewDimension::D2, true),
                ),
                (wgpu::ShaderStages::FRAGMENT, bindings::FILTERING_SAMPLER),
            ],
        )
    }

    pub fn new(device: &wgpu::Device, layout: wgpu::BindGroupLayout) -> Self {
        let (_texture, bind) = Self::allocate(device, &layout, 1);
        Self {
            layout,
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            texture: _texture,
            bind,
            #[cfg(all(target_os = "linux", feature = "system-text"))]
            side: 1,
        }
    }
    fn allocate(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        side: u32,
    ) -> (wgpu::Texture, wgpu::BindGroup) {
        let texture = crate::texture::create_2d(
            device,
            Some("Plico glyph atlas"),
            crate::texture::extent_2d([side, side]),
            1,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        let view = texture.create_view(&Default::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("glyph bilinear sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bind = bindings::group(
            device,
            None,
            layout,
            [
                wgpu::BindingResource::TextureView(&view),
                wgpu::BindingResource::Sampler(&sampler),
            ],
        );
        (texture, bind)
    }
    #[cfg(all(target_os = "linux", feature = "system-text"))]
    pub fn ensure_size(&mut self, device: &wgpu::Device, side: u32) {
        if self.side != side {
            let (texture, bind) = Self::allocate(device, &self.layout, side);
            self.texture = texture;
            self.bind = bind;
            self.side = side;
        }
    }
}
