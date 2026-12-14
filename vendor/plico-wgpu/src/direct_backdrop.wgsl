@group(2) @binding(0)
var<uniform> plico_direct_composite: PlicoBackdropCompositeState;
@group(3) @binding(0)
var plico_direct_clip_mask: texture_2d<f32>;
@group(3) @binding(1)
var plico_direct_clip_sampler: sampler;

@fragment
fn fs_direct_composite(input: PlicoVertexOutput) -> @location(0) vec4f {
    let position = input.position.xy;
    let state = plico_direct_composite;
    let world = position + state.flags.xy;
    let coverage = plico_backdrop_coverage(world, state, plico_direct_clip_mask, plico_direct_clip_sampler);
    let uv = (position - state.region.xy) / state.region.zw;
    let pixel = plico_effect(uv);
    let previous = backdrop_original_mapped_at_lod(uv, 0.);
    return mix(previous, pixel, coverage * state.blend.x);
}
