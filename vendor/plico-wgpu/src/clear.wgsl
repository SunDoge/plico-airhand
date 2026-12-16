struct Frame {
    size_time_scale: vec4f,
    origin: vec4f,
}
@group(0) @binding(0)
var<uniform> frame: Frame;
struct Replacement {
    @builtin(position) position: vec4f,
    @interpolate(flat)
    @location(0) color: vec4f,
}
@vertex
fn vs(@builtin(vertex_index) index: u32, @location(0) rect: vec4f, @location(1) color: vec4f) -> Replacement {
    let corners = array<vec2f, 6>(
            vec2f(0., 0.),
            vec2f(1., 0.),
            vec2f(0., 1.),
            vec2f(0., 1.),
            vec2f(1., 0.),
            vec2f(1., 1.),
        );
    let pixel = rect.xy + corners[index] * rect.zw;
    let position = pixel / frame.size_time_scale.xy * vec2f(2., -2.) + vec2f(-1., 1.);
    return Replacement(vec4f(position, 0., 1.), color);
}
@fragment
fn fs(input: Replacement) -> @location(0) vec4f {
    return input.color;
}
