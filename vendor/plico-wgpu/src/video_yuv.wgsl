// YCbCr math follows MyGO e577a4d7 internal/gpu/metal/shader.metal.
// MIT, Copyright (c) 2026 MyGo contributors. See third_party/mygo-LICENSE.
fn video_rgb(y: f32, cbcr: vec2f, colorimetry: vec3f) -> vec3f {
    let k = colorimetry.xy;
    var luma = y;
    var color = cbcr - 128.0 / 255.0;
    if colorimetry.z < 0.5 {
        luma = (luma - 16.0 / 255.0) * (255.0 / 219.0);
        color *= 255.0 / 224.0;
    }
    let red = luma + 2.0 * (1.0 - k.x) * color.y;
    let blue = luma + 2.0 * (1.0 - k.y) * color.x;
    let green = (luma - k.x * red - k.y * blue) / (1.0 - k.x - k.y);
    return clamp(vec3f(red, green, blue), vec3f(0.0), vec3f(1.0));
}

fn video_chroma_uv(luma_position: vec2f, chroma_size: vec2f, siting_offset: vec2f) -> vec2f {
    // Each chroma sample covers 2×2 luma pixels, including a partial final block.
    return (luma_position + siting_offset) / (2.0 * chroma_size);
}
