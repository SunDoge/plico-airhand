@group(1) @binding(2)
var video_chroma: texture_2d<f32>;

@fragment
fn fs_video(input: Vertex) -> @location(0) vec4f {
    let world = (input.position.xy - frame.origin.zw) + frame.origin.xy;
    let clip_alpha = clip_coverage(world, input.clip, input.clip_params, input.mask_rect);
    let alpha = input.color.a * clip_alpha * coverage(input.local, input.size, input.radii);
    if alpha <= 0.0 {
        discard;
    }
    let luma_size = vec2f(textureDimensions(glyph_atlas));
    let chroma_size = vec2f(textureDimensions(video_chroma));
    let uv = video_chroma_uv(input.uv * luma_size, chroma_size, input.gradient.xy);
    let luma = textureSampleLevel(glyph_atlas, glyph_sampler, input.uv, 0.0).r;
    let cbcr = textureSampleLevel(video_chroma, glyph_sampler, uv, 0.0).rg;
    return vec4f(video_rgb(luma, cbcr, input.color2.xyz) * alpha, alpha);
}
