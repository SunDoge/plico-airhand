pub fn color_target(
    device: &wgpu::Device,
    label: &str,
    size: [u32; 2],
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    texture_2d(
        device,
        label,
        size,
        format,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
    )
}

pub fn texture_2d(
    device: &wgpu::Device,
    label: &str,
    size: [u32; 2],
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    plico_wgpu::texture::create_2d(
        device,
        Some(label),
        plico_wgpu::texture::extent_2d(size),
        1,
        format,
        usage,
    )
}
