// Area reduction of premultiplied RGBA, including odd and one-pixel axes.
@group(0) @binding(0)
var source: texture_2d<f32>;
@fragment
fn fs(@builtin(position) p: vec4f) -> @location(0) vec4f {
    let input_size = textureDimensions(source);
    let output_size = max(input_size / 2u, vec2u(1u));
    let xy = vec2u(p.xy);
    return prefilter_area(xy, 0u, input_size, output_size);
}

fn load_area_sample(position: vec2i, layer: u32) -> vec4f {
    return textureLoad(source, position, 0);
}
