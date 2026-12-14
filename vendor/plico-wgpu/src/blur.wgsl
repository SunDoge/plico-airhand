// Fixed backdrop workspaces always extend the nearest edge pixel.
override FIXED_CLAMP: bool = false;
struct Params {
    sigma: f32,
    axis: u32,
    edge: u32,
    padding: u32,
    ink: vec4u,
    weight: f32,
}
@group(0) @binding(0)
var source: texture_2d<f32>;
@group(0) @binding(1)
var destination: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(2)
var<uniform> params: Params;
// The horizontal pass only visits rows with source coverage. The vertical
// pass is restricted to those rows, so older contents of the pooled temporary
// texture cannot appear in the result.
fn blur_ink(id: vec2i, size: vec2i, radius: i32, falloff: f32) {
    let horizontal = params.axis == 0u;
    let ink = vec4i(params.ink);
    let pixel = id + vec2i(0, select(0, ink.y, horizontal));
    if any(pixel >= size) || (horizontal && pixel.y >= ink.w) {
        return;
    }
    let delta = select(vec2i(0, 1), vec2i(1, 0), horizontal);
    let center = select(pixel.y, pixel.x, horizontal);
    let start = max(-radius, select(ink.y, ink.x, horizontal) - center);
    let end = min(radius, select(ink.w, ink.z, horizontal) - 1 - center);
    var sum = vec4f(0.);
    for(var i = start; i <= end; i++) {
        let w = exp(falloff * f32(i * i));
        sum += textureLoad(source, pixel + delta * i, 0) * w;
    }
    textureStore(destination, pixel, sum / params.weight);
}
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    let size = vec2i(textureDimensions(source));
    if any(vec2i(id.xy) >= size) {
        return;
    }
    let radius = i32(select(u32(ceil(4. * params.sigma)), params.padding, params.padding > 0u));
    // Sigma and axis are uniform for the whole pass; hoist them out of the
    // tap loop so each texel only does one multiply and one exp.
    let falloff = -0.5 / (params.sigma * params.sigma);
    if !FIXED_CLAMP && params.ink.w != 0u {
        blur_ink(vec2i(id.xy), size, radius, falloff);
        return;
    }
    let delta = select(vec2i(0, 1), vec2i(1, 0), params.axis == 0u);
    let center = select(i32(id.y), i32(id.x), params.axis == 0u);
    let extent = select(size.y, size.x, params.axis == 0u);
    var sum = vec4f(0.);
    var weight = 0.;
    for(var i = -radius; i <= radius; i++) {
        let w = exp(falloff * f32(i * i));
        var at = center + i;
        weight += w;
        if FIXED_CLAMP {
            at = clamp(at, 0, extent - 1);
        } else if at < 0 || at >= extent {
            if params.edge == 0u {
                continue;
            }
            at = coordinate(at, extent);
        }
        sum += textureLoad(source, vec2i(id.xy) + delta * (at - center), 0) * w;
    }
    textureStore(destination, vec2i(id.xy), sum / weight);
}
