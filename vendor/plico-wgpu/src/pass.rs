//! Render passes with one stored color attachment and no multisample resolve.
use wgpu::{
    Color, CommandEncoder, LoadOp, Operations, RenderPass, RenderPassColorAttachment,
    RenderPassDescriptor, StoreOp, TextureView,
};

#[inline]
pub fn color_attachment(view: &TextureView, load: LoadOp<Color>) -> RenderPassColorAttachment<'_> {
    RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: Operations {
            load,
            store: StoreOp::Store,
        },
    }
}

#[inline]
pub fn color<'encoder>(
    encoder: &'encoder mut CommandEncoder,
    label: Option<&str>,
    view: &TextureView,
    load: LoadOp<Color>,
) -> RenderPass<'encoder> {
    encoder.begin_render_pass(&RenderPassDescriptor {
        label,
        color_attachments: &[Some(color_attachment(view, load))],
        ..Default::default()
    })
}
