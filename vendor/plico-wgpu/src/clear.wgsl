struct Frame {
    size_time_scale: vec4f,
    background: vec4f,
    origin: vec4f,
}
@group(0) @binding(0)
var<uniform> frame: Frame;
@vertex
fn vs(@builtin(vertex_index) index: u32, @location(0) rect: vec4f) -> @builtin(position) vec4f {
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
    return vec4f(position, 0., 1.);
}
@fragment
fn fs() -> @location(0) vec4f {
    return frame.background;
}
