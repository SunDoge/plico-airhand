// Negative placements encode a texel offset in the shared atlas.
// Positive placements sample the entire standalone mask.
fn plico_sample_clip_mask(
    mask: texture_2d<f32>,
    mask_sampler: sampler,
    local: vec2f,
    size: vec2f,
    placement: f32,
) -> f32 {
    var uv = local / size;
    if placement < 0. {
        let dimensions = vec2f(textureDimensions(mask, 0));
        let offset = -placement - 1.;
        let row = floor(offset / dimensions.x);
        uv = (local + vec2f(offset - row * dimensions.x, row)) / dimensions;
    }
    return textureSampleLevel(mask, mask_sampler, uv, 0.).r;
}
