struct PlicoBackdropCompositeState {
    region: vec4f,
    clip: vec4f,
    mask: vec4f,
    flags: vec4f,
    blend: vec4f,
}

fn plico_backdrop_coverage(
    world: vec2f,
    state: PlicoBackdropCompositeState,
    clip_mask: texture_2d<f32>,
    clip_sampler: sampler,
) -> f32 {
    var coverage = 1.;
    if state.flags.w > 1.5 {
        coverage = plico_analytic_clip_coverage(world, state.clip, state.mask, state.flags.w);
    } else if state.flags.w > 0.5 {
        coverage = plico_shape_coverage(world - state.clip.xy, state.clip.zw, vec4f(0.));
    } else if any(world < state.clip.xy) || any(world >= state.clip.xy + state.clip.zw) {
        discard;
    }
    if state.flags.z != 0. {
        if any(world < state.mask.xy) || any(world >= state.mask.xy + state.mask.zw) {
            discard;
        }
        coverage *= plico_sample_clip_mask(
                clip_mask,
                clip_sampler,
                world - state.mask.xy,
                state.mask.zw,
                state.flags.z,
            );
    }
    if coverage <= 0. {
        discard;
    }
    return coverage;
}
