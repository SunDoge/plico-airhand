// Same area kernel/quantization as the single-surface render fallback.
@group(0) @binding(0)
var source: texture_2d_array<f32>;
@group(0) @binding(1)
var destination: texture_storage_2d_array<rgba8unorm, write>;
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= textureDimensions(destination)) {
        return;
    }
    let input_size = textureDimensions(source);
    let output_size = max(input_size / 2u, vec2u(1u));
    let xy = id.xy;
    textureStore(destination, vec2i(id.xy), i32(id.z), prefilter_area(xy, id.z, input_size, output_size));
}

fn load_area_sample(position: vec2i, layer: u32) -> vec4f {
    return textureLoad(source, position, i32(layer), 0);
}
