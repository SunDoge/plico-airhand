// Area prefilter a single mip step, including odd dimensions. Views expose
// exactly one source/destination level; no frame or application uniforms.
@group(0) @binding(0)
var source: texture_2d<f32>;
@group(0) @binding(1)
var destination: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    let output_size = textureDimensions(destination);
    if any(id.xy >= output_size) {
        return;
    }
    let input_size = textureDimensions(source);
    textureStore(destination, vec2i(id.xy), prefilter_area(id.xy, 0u, input_size, output_size));
}

fn load_area_sample(position: vec2i, layer: u32) -> vec4f {
    return textureLoad(source, position, 0);
}
