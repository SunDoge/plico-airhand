@group(0) @binding(0)
var output: texture_2d<f32>;
@group(0) @binding(1)
var backdrop: texture_2d<f32>;
@group(0) @binding(2)
var<uniform> state: PlicoBackdropCompositeState;
@group(1) @binding(0)
var clip_mask: texture_2d<f32>;
@group(1) @binding(1)
var clip_sampler: sampler;
@fragment
fn fs(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let world = position.xy + state.flags.xy;
    let coverage = plico_backdrop_coverage(world, state, clip_mask, clip_sampler);
    let uv = (position.xy - state.region.xy) / state.region.zw;
    let dimensions = vec2i(textureDimensions(output));
    let pixel = textureLoad(output, clamp(vec2i(uv * vec2f(dimensions)), vec2i(0), dimensions - 1), 0);
    let at = position.xy + state.blend.zw;
    let previous = textureLoad(backdrop, vec2i(at), 0);
    return mix(previous, pixel, coverage * state.blend.x);
}
