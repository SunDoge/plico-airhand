//! A group's backdrop is its already-painted ancestors plus its own prior ink.
//! The complete group result is mixed with this snapshot exactly once, using
//! replacement compositing so translucent parent pixels are not counted twice.
#[derive(Clone)]
pub(crate) struct Context {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub origin: [f32; 2],
    pub size: [u32; 2],
}
impl Context {
    pub fn new(device: &wgpu::Device, size: [u32; 2], origin: [f32; 2]) -> Self {
        let texture = crate::texture::create_2d(
            device,
            Some("group backdrop context"),
            crate::texture::extent_2d(size),
            1,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
        );
        let view = texture.create_view(&Default::default());
        Self {
            texture,
            view,
            origin,
            size,
        }
    }
}

impl Context {
    pub fn seed(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        origin: [f32; 2],
    ) {
        let target = view.texture();
        let size = [target.width(), target.height()];
        let dx = (origin[0] - self.origin[0]) as i64;
        let dy = (origin[1] - self.origin[1]) as i64;
        let sx = dx.max(0) as u32;
        let sy = dy.max(0) as u32;
        let tx = (-dx).max(0) as u32;
        let ty = (-dy).max(0) as u32;
        let w = self.size[0]
            .saturating_sub(sx)
            .min(size[0].saturating_sub(tx));
        let h = self.size[1]
            .saturating_sub(sy)
            .min(size[1].saturating_sub(ty));
        let covers_target = tx == 0 && ty == 0 && w == size[0] && h == size[1];
        // A full copy initializes every pixel of the reused target.
        if !covers_target {
            let _clear = crate::pass::color(
                encoder,
                Some("initialize group context"),
                view,
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
        }
        if w > 0 && h > 0 {
            encoder.copy_texture_to_texture(
                crate::texture::copy_at(&self.texture, [sx, sy, 0]),
                crate::texture::copy_at(target, [tx, ty, 0]),
                crate::texture::extent_2d([w, h]),
            );
        }
    }
}
