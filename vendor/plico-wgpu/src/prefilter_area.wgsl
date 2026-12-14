// Area reduction in integer source/destination coordinates, including odd axes.
fn prefilter_area(xy: vec2u, layer: u32, input_size: vec2u, output_size: vec2u) -> vec4f {
    let start = xy * input_size;
    let end = (xy + 1u) * input_size;
    let first = start / output_size;
    let last = (end + output_size - 1u) / output_size;
    var sum = vec4f(0.);
    for(var y = first.y; y < last.y; y++) {
        let wy = min((y + 1u) * output_size.y, end.y) - max(y * output_size.y, start.y);
        for(var x = first.x; x < last.x; x++) {
            let wx = min((x + 1u) * output_size.x, end.x) - max(x * output_size.x, start.x);
            sum += load_area_sample(vec2i(i32(x), i32(y)), layer) * f32(wx) * f32(wy);
        }
    }
    let average = sum / (f32(input_size.x) * f32(input_size.y));
    // Match CPU half-up quantization as closely as f32 precision permits.
    return floor(clamp(average, vec4f(0.), vec4f(1.)) * 255. + 0.5) / 255.;
}
