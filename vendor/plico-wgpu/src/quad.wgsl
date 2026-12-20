struct Frame {
    size_time_scale: vec4f,
    origin: vec4f,
}
@group(0) @binding(0)
var<uniform> frame: Frame;
@group(1) @binding(0)
var glyph_atlas: texture_2d<f32>;
@group(1) @binding(1)
var glyph_sampler: sampler;
@group(2) @binding(0)
var clip_mask: texture_2d<f32>;
@group(2) @binding(1)
var clip_sampler: sampler;
// PLICO_INTERFACE
// PLICO_MATERIAL
struct QuadGeometry {
    position: vec4f,
    local: vec2f,
    size: vec2f,
}
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) local: vec2f,
    @interpolate(flat)
    @location(1) size: vec2f,
    @interpolate(flat)
    @location(2) color: vec4f,
    @interpolate(flat)
    @location(3) color2: vec4f,
    @interpolate(flat)
    @location(4) border: vec4f,
    @interpolate(flat)
    @location(5) config: vec4f,
    @interpolate(flat)
    @location(6) clip: vec4f,
    @location(7) uv: vec2f,
    @interpolate(flat)
    @location(8) gradient: vec4f,
    @interpolate(flat)
    @location(9) clip_params: vec4f,
    @interpolate(flat)
    @location(10) mask_rect: vec4f,
    @interpolate(flat)
    @location(11) radii: vec4f,
    @interpolate(flat)
    @location(12) third_color: vec4f,
}
fn quad_corner(index: u32) -> vec2f {
    let corners = array<vec2f, 6>(vec2f(0, 0), vec2f(1, 0), vec2f(0, 1), vec2f(0, 1), vec2f(1, 0), vec2f(1, 1));
    return corners[index];
}
fn quad_local(index: u32, size: vec2f) -> vec2f {
    // Include the 1px antialiasing fringe, rather than clipping it at the quad.
    return quad_corner(index) * (size + 2.) - 1.;
}

fn quad_position(world: vec2f) -> vec4f {
    return vec4f((world - frame.origin.xy) / frame.size_time_scale.xy * vec2f(2, -2) + vec2f(-1, 1), 0, 1);
}

fn quad_geometry(index: u32, rect: vec4f) -> QuadGeometry {
    let local = quad_local(index, rect.zw);
    return QuadGeometry(quad_position(rect.xy + local), local, rect.zw);
}

const OUTER_SHADOW: f32 = 10.;

fn image_geometry(index: u32, rect: vec4f, core: vec4f, ring: bool) -> QuadGeometry {
    if !ring {
        return quad_geometry(index, rect);
    }
    let low = rect.xy - 1.;
    let high = rect.xy + rect.zw + 1.;
    let strips = array<vec4f, 4>(
            vec4f(low, high.x, core.y),
            vec4f(low.x, core.w, high),
            vec4f(low.x, core.y, core.x, core.w),
            vec4f(core.z, core.y, high.x, core.w),
        );
    let bounds = strips[index / 6u];
    let world = mix(bounds.xy, bounds.zw, quad_corner(index % 6u));
    return QuadGeometry(quad_position(world), world - rect.xy, rect.zw);
}

fn glyph_geometry(index: u32, rect: vec4f, pixel_aligned: bool) -> QuadGeometry {
    if !pixel_aligned {
        return quad_geometry(index, rect);
    }
    // Pixel-aligned bitmaps do not need samples outside their raster extent.
    let local = quad_corner(index) * rect.zw;
    return QuadGeometry(quad_position(rect.xy + local), local, rect.zw);
}

fn oriented_quad_geometry(index: u32, rect: vec4f, orientation: vec4f) -> QuadGeometry {
    if orientation.z <= 0. {
        return quad_geometry(index, rect);
    }
    let local = quad_local(index, orientation.zw);
    let delta = local - orientation.zw * 0.5;
    let center = rect.xy + rect.zw * 0.5;
    let world = center + orientation.x * delta + orientation.y * vec2f(-delta.y, delta.x);
    return QuadGeometry(quad_position(world), local, orientation.zw);
}
@vertex
fn vs_main(
    @builtin(vertex_index) index: u32,
    @location(0) rect: vec4f,
    @location(1) color: vec4f,
    @location(2) color2: vec4f,
    @location(3) border: vec4f,
    @location(4) config: vec4f,
    @location(5) clip: vec4f,
    @location(6) uv: vec4f,
    @location(7) gradient: vec4f,
    @location(8) clip_params: vec4f,
    @location(9) mask_rect: vec4f,
    @location(10) radii: vec4f,
) -> Vertex {
    let split_image = config.z == 4. && config.y < 0.;
    var geometry: QuadGeometry;
    if config.z == 3. && config.w > 0. {
        geometry = glyph_geometry(index, rect, true);
    } else if split_image {
        geometry = image_geometry(index, rect, gradient, true);
    } else if config.z == OUTER_SHADOW {
        geometry = image_geometry(index, rect, uv, uv.z > uv.x);
    } else {
        geometry = oriented_quad_geometry(index, rect, select(vec4f(0.), uv, config.z == 0.));
    }
    let local = geometry.local;
    let world = rect.xy + local;
    var out: Vertex;
    out.position = geometry.position;
    out.local = local;
    out.size = geometry.size;
    out.color = color;
    out.color2 = color2;
    out.clip_params = clip_params;
    out.mask_rect = mask_rect;
    out.radii = radii;
    // Reconstruct shadow positions from a flat origin. Interpolating local
    // coordinates across four strips can round differently from a full quad.
    out.third_color = select(uv, rect, config.z == OUTER_SHADOW);
    out.gradient = select(gradient, vec4f(0.), split_image);
    out.uv = uv.xy + local / rect.zw * uv.zw;
    if config.z == 4. && config.x < 0. {
        out.uv = local / rect.zw;
    } else if config.z == 4. && clip_params.y > 0.5 {
        out.uv = vec2f(uv.x * world.x + uv.z * world.y, uv.y * world.x + uv.w * world.y) + gradient.zw;
    }
    out.border = border;
    out.config = config;
    out.clip = clip;
    return out;
}
fn coverage(p: vec2f, size: vec2f, radii: vec4f) -> f32 {
    return plico_shape_coverage(p, size, radii);
}

fn projected_pixel_cdf(position: f32, sides: vec2f) -> f32 {
    // Projecting the pixel square onto the normal gives a trapezoid.
    // Its shoulders become triangles except at an axis-aligned edge.
    let major = max(sides.x, sides.y);
    let minor = min(sides.x, sides.y);
    let reach = max(0.5 * (major + minor) - abs(position), 0.);
    let shoulder = min(reach, minor);
    let tail = (max(reach - minor, 0.) + 0.5 * shoulder * shoulder / max(minor, 1e-6)) / major;
    return select(tail, 1. - tail, position >= 0.);
}

fn circle_interval(midpoint: f32, perpendicular: f32, gain: f32, radius: f32, sides: vec2f) -> f32 {
    let reach = sqrt(max(radius * radius - perpendicular * perpendicular, 0.));
    let low = (midpoint - reach) * gain;
    let high = (midpoint + reach) * gain;
    return projected_pixel_cdf(high, sides) - projected_pixel_cdf(low, sides);
}

fn elliptical_ring_coverage(p: vec2f, axes: vec4f, inner_ratio: f32) -> f32 {
    let minor = axes.xy;
    let major = vec2f(-minor.y, minor.x);
    let circle = vec2f(dot(p, minor), dot(p, major)) * axes.zw;
    let gradient = circle * axes.zw;
    // Intersect the physical normal with both circles in normalized
    // coordinates, then use the pixel's area along that normal. Both sides
    // contribute even when the ellipse becomes narrower than a pixel.
    var normal = vec2f(1., 0.);
    if length(gradient) > 1e-8 {
        normal = normalize(gradient);
    }
    // For a subpixel ellipse, resolve the narrow cross-section even at
    // its centerline, where its gradient otherwise points along the tip.
    let thin = clamp(2. * axes.z - 1., 0., 1.);
    let across = vec2f(select(-1., 1., normal.x >= 0.), 0.);
    normal = normalize(mix(normal, across, thin));
    let step = normal * axes.zw;
    let gain = 1. / length(step);
    let direction = step * gain;
    let midpoint = -dot(circle, direction);
    let perpendicular = dot(circle, vec2f(-direction.y, direction.x));
    let sides = abs(minor * normal.x + major * normal.y);
    let outer = circle_interval(midpoint, perpendicular, gain, 1., sides);
    let inner = circle_interval(midpoint, perpendicular, gain, inner_ratio, sides);
    return max(outer - inner, 0.);
}

fn circular_arc_coverage(p: vec2f, radius: f32, half_width: f32, directions: vec4f, flags: f32) -> f32 {
    let start = directions.xy;
    let end = directions.zw;
    let from_start = dot(p, vec2f(-start.y, start.x));
    let from_end = dot(p, vec2f(end.y, -end.x));
    let long = flags >= 2.;
    let round = flags == 1. || flags == 3.;
    let radial_distance = abs(length(p) - radius);
    if round {
        let inside = select(min(from_start, from_end), max(from_start, from_end), long) >= 0.;
        var distance = radial_distance;
        if !inside {
            distance = min(length(p - radius * start), length(p - radius * end));
        }
        return clamp(0.5 + half_width - distance, 0., 1.);
    }
    let edges = clamp(vec2f(0.5) + vec2f(from_start, from_end), vec2f(0.), vec2f(1.));
    let angular = clamp(edges.x + edges.y - select(1., 0., long), 0., 1.);
    return min(angular, clamp(0.5 + half_width - radial_distance, 0., 1.));
}
// A merged box must preserve the two source-over operations even where
// both edges are antialiased or the clip has fractional coverage.
fn border_over_fill(fill: vec4f, rim: vec4f, outer: f32, edge: f32, clip: f32) -> vec4f {
    let stroke = rim.a * edge * clip;
    let base = fill.a * outer * clip * (1. - stroke);
    return vec4f(fill.rgb * base + rim.rgb * stroke, base + stroke);
}

fn contour_pixel(
    p: vec2f,
    size: vec2f,
    radius: f32,
    smoothing: f32,
    width: f32,
    fill: vec4f,
    rim: vec4f,
    merged: bool,
    clip: f32,
) -> vec4f {
    // Outside both corner footprints a uniform inset just shifts the
    // straight edge. Subpixel holes still need exact area coverage.
    let inset = min(p, size - p);
    let reach = max(1.528665 * radius + 0.25, width + 0.5);
    let inner_size = size - vec2f(2. * width);
    var outer: f32;
    var inner = 0.;
    if max(inset.x, inset.y) >= reach && min(inner_size.x, inner_size.y) >= 1. {
        let d = min(inset.x, inset.y) + 0.5;
        outer = clamp(d, 0., 1.);
        inner = select(0., clamp(d - width, 0., 1.), width > 0.);
    } else {
        outer = shadow_contour_coverage(p, size, radius, smoothing);
        if width > 0. && all(inner_size > vec2f(0.)) {
            inner = shadow_contour_coverage(p - vec2f(width), inner_size, max(radius - width, 0.), smoothing);
        }
    }
    let edge = max(outer - inner, 0.);
    if merged {
        return border_over_fill(fill, rim, outer, edge, clip);
    }
    let alpha = fill.a * edge * clip;
    return vec4f(fill.rgb * alpha, alpha);
}

fn shadow_inset_field(p: vec2f, size: vec2f, radius: f32, smoothing: f32) -> f32 {
    let half_size = size * 0.5;
    let extent = 1.528665 * radius;
    if smoothing == 1. && extent <= min(half_size.x, half_size.y) {
        return continuous_field(p - half_size, half_size, extent);
    }
    return shadow_contour_field(p - half_size, size, radius, smoothing);
}

// For an unclamped fully continuous corner the contour is scale invariant.
// Fit its normalized inset in sqrt(height) to resolve the horizontal tangent.
// scripts/check-shadow-inset.py reproduces the coefficients and checks
// the sampled error (< 0.00022 of the extent). Use only for sigma >= r/2.
fn full_corner_inset(v: f32, extent: f32) -> f32 {
    if v >= extent {
        return 0.;
    }
    let t = sqrt(max(v / extent, 0.));
    var a: vec4f;
    var b: vec2f;
    var u: f32;
    if t < 0.0625 {
        u = 32. * t - 1.;
        a = vec4f(0.91920294, -0.10282153, -0.03202473, -0.01117062);
        b = vec2f(0.00388226, 0.00513586);
    } else if t < 0.125 {
        u = 32. * t - 3.;
        a = vec4f(0.65771523, -0.09458693, 0.02242137, -0.00876253);
        b = vec2f(0.00048466, 0.00161006);
    } else if t < 0.44 {
        u = (t - 0.2825) / 0.1575;
        a = vec4f(0.34451435, -0.17826856, 0.03150943, -0.01158192);
        b = vec2f(0.00805855, -0.00473149);
    } else {
        u = (t - 0.72) / 0.28;
        a = vec4f(0.02448121, -0.0713469, 0.08294042, -0.03224802);
        b = vec2f(-0.01276795, 0.00872956);
    }
    let fraction = a.x + u * (a.y + u * (a.z + u * (a.w + u * (b.x + u * b.y))));
    return extent * clamp(fraction, 0., 1.);
}

// Horizontal contour inset at height v. The field blends before solving so
// fractional smoothing follows exactly the CPU contour, rather than mixing spans.
fn shadow_contour_inset(v: f32, size: vec2f, r: f32, smoothing: f32) -> f32 {
    let extent = 1.528665 * r;
    if v >= extent {
        return 0.;
    }
    var lo = 0.;
    if v < r {
        lo = r - sqrt(max(v * (2. * r - v), 0.));
    }
    var hi = extent - sqrt(max(v * (2. * extent - v), 0.));
    var dlo = shadow_inset_field(vec2f(lo, v), size, r, smoothing);
    var dhi = shadow_inset_field(vec2f(hi, v), size, r, smoothing);
    if dlo <= 0. {
        return lo;
    }
    if dhi >= 0. {
        return hi;
    }
    var side = 0;
    for(var n = 0u; n < 4u; n++) {
        let m = (lo * dhi - hi * dlo) / (dhi - dlo);
        let dm = shadow_inset_field(vec2f(m, v), size, r, smoothing);
        if abs(dm) < 0.0001 {
            return m;
        }
        if dm > 0. {
            lo = m;
            dlo = dm;
            if side == 1 {
                dhi *= 0.5;
            }
            side = 1;
        } else {
            hi = m;
            dhi = dm;
            if side == -1 {
                dlo *= 0.5;
            }
            side = -1;
        }
    }
    return clamp((lo * dhi - hi * dlo) / (dhi - dlo), lo, hi);
}

// Normal CDF approximation (maximum absolute error below 8e-8).
fn normal_cdf(x: f32) -> f32 {
    let a = abs(x);
    let t = 1. / (1. + 0.2316419 * a);
    let tail = 0.39894228 * exp(-0.5 * a * a) * t
        * (0.31938153 + t * (-0.35656378 + t * (1.78147794 + t * (-1.82125598 + t * 1.33027443))));
    return select(tail, 1. - tail, x >= 0.);
}
// Integrate the horizontal Gaussian analytically, then use bounded midpoint
// quadrature vertically (8/16-point Gauss-Legendre for continuous contours,
// legacy 32-point midpoint for circles). Restrict to four sigma around this pixel.
fn shadow_coverage(p: vec2f, size: vec2f, radius: f32, sigma: f32, smoothing: f32) -> f32 {
    let r = clamp(radius, 0., min(size.x, size.y) * 0.5);
    if sigma <= 0. {
        return shadow_contour_coverage(p, size, r, smoothing);
    }
    let continuous = smoothing > 0. && r > 0. && r < min(size.x, size.y) * 0.5;
    let extent = select(r, 1.528665 * r, continuous);
    // Away from corners on a long edge, the other three sides
    // are at least six sigma away. Only the nearest CDF contributes.
    let nearest = min(p, size - p);
    if min(size.x, size.y) >= 12. * sigma && max(nearest.x, nearest.y) >= max(6. * sigma, extent + 4. * sigma) {
        return normal_cdf(min(nearest.x, nearest.y) / sigma);
    }
    // Neither central strip can see a corner within the four-sigma kernel.
    // This keeps long panel edges analytic instead of solving a corner for
    // every top/bottom pixel across the entire panel width.
    if r <= 0. || (p.y - 4. * sigma >= extent && p.y + 4. * sigma <= size.y - extent)
        || (p.x - 4. * sigma >= extent && p.x + 4. * sigma <= size.x - extent) {
        return (normal_cdf((size.x - p.x) / sigma) - normal_cdf(-p.x / sigma))
            * (normal_cdf((size.y - p.y) / sigma) - normal_cdf(-p.y / sigma));
    }
    let lo = max(0., p.y - 4. * sigma);
    let hi = min(size.y, p.y + 4. * sigma);
    if hi <= lo {
        return 0.;
    }
    // Narrow kernels can cross a steep part of the contour in a single
    // sample. Keep the denser rule there, even for a very large panel.
    let broad = sigma * 2. >= r;
    let count = select(32u, select(16u, 8u, broad), continuous);
    let step = (hi - lo) / f32(count);
    let broad_nodes = array<f32, 4>(0.1834346425, 0.5255324099, 0.7966664774, 0.9602898565);
    let broad_weights = array<f32, 4>(0.3626837834, 0.3137066459, 0.2223810345, 0.1012285363);
    // For isolated corners the opposite edge is at least eight sigma
    // away throughout the kernel. Fold to the nearest two edges and
    // evaluate just one horizontal CDF per quadrature point.
    if broad && continuous && smoothing == 1. && min(size.x, size.y) >= 2. * (extent + 6. * sigma) {
        let near = min(p, size - p);
        let lower = max(0., near.y - 4. * sigma);
        let half_span = (near.y + 4. * sigma - lower) * 0.5;
        var integral = 0.;
        for(var k = 0u; k < 8u; k++) {
            let node = broad_nodes[k % 4u];
            let y = lower + half_span * (1. + select(-node, node, k >= 4u));
            let horizontal = normal_cdf((near.x - full_corner_inset(y, extent)) / sigma);
            let z = (y - near.y) / sigma;
            integral += horizontal * exp(-0.5 * z * z) * broad_weights[k % 4u];
        }
        return clamp(integral * half_span * 0.39894228 / sigma, 0., 1.);
    }
    let nodes = array<f32, 8>(
            0.0950125098,
            0.2816035508,
            0.4580167777,
            0.6178762444,
            0.7554044084,
            0.8656312024,
            0.9445750231,
            0.9894009350,
        );
    let weights = array<f32, 8>(
            0.1894506105,
            0.1826034150,
            0.1691565194,
            0.1495959888,
            0.1246289713,
            0.0951585117,
            0.0622535239,
            0.0271524594,
        );
    var sum = 0.;
    for(var i = 0u; i < count; i++) {
        var y = lo + (f32(i) + 0.5) * step;
        var weight = step;
        if continuous {
            let j = min(i, count - 1u - i);
            var node = nodes[j];
            weight = weights[j];
            if broad {
                node = broad_nodes[j];
                weight = broad_weights[j];
            }
            y = (lo + hi) * 0.5 + select(-node, node, i >= count / 2u) * (hi - lo) * 0.5;
            weight *= (hi - lo) * 0.5;
        }
        let dy = max(abs(y - size.y * 0.5) - (size.y * 0.5 - r), 0.);
        var inset = r - sqrt(max(r * r - dy * dy, 0.));
        if broad && continuous && smoothing == 1. && extent <= min(size.x, size.y) * 0.5 {
            inset = full_corner_inset(min(y, size.y - y), extent);
        } else if continuous {
            inset = shadow_contour_inset(min(y, size.y - y), size, r, smoothing);
        }
        let horizontal = normal_cdf((size.x - inset - p.x) / sigma) - normal_cdf((inset - p.x) / sigma);
        let z = (y - p.y) / sigma;
        sum += horizontal * exp(-0.5 * z * z) * weight;
    }
    return clamp(sum * 0.39894228 / sigma, 0., 1.);
}
// Mitchell-Netravali reconstruction with B=C=1/3. Source texels are
// already premultiplied; clamp ringing back into valid premultiplied RGBA.
fn cubic_weight(value: f32) -> f32 {
    let x = abs(value);
    if x < 1. {
        return (7. * x * x * x - 12. * x * x + 16. / 3.) / 6.;
    }
    if x < 2. {
        return ((-7. / 3. * x + 12.) * x * x - 20. * x + 32. / 3.) / 6.;
    }
    return 0.;
}
fn image_coordinate(x: i32, size: i32, mode: f32) -> i32 {
    if mode < 0.5 {
        return clamp(x, 0, size - 1);
    }
    if mode < 1.5 {
        return ((x % size) + size) % size;
    }
    let p = ((x % (2 * size)) + 2 * size) % (2 * size);
    return min(p, 2 * size - 1 - p);
}
fn image_color(sampled: vec4f, params: vec4f, color: vec4f) -> vec4f {
    if all(params.yz == vec2f(0.)) {
        return sampled * color.a;
    }
    var pixel: vec4f;
    var opacity = color.a;
    if params.z > 1.5 && params.z < 3.5 {
        // Match the byte-coverage rounding of the CPU path rasterizer.
        let coverage_byte = round(select(sampled.a, sampled.r, params.z > 2.5) * 255.);
        let color_bytes = round(color * 255.);
        pixel = floor((coverage_byte * color_bytes + 255.) / 256.) / 255.;
        opacity = params.w;
    } else {
        // Tint uses the same straight color for both RGBA textures and
        // single-channel tiles in the coverage atlas.
        let coverage = select(sampled.a, sampled.r, params.z > 3.5);
        pixel = select(sampled, vec4f(color.rgb * coverage, coverage), params.z > 0.5);
    }
    if params.y > 0.5 {
        pixel = vec4f(vec3f(dot(pixel.rgb, vec3f(0.2126, 0.7152, 0.0722))), pixel.a);
    }
    return pixel * opacity;
}

fn path_gradient_color(
    colors: array<vec4f, 4>,
    local: vec2f,
    gradient: vec4f,
    stops: vec4f,
    encoded_mode: f32,
    alpha: f32,
) -> vec4f {
    // The mode carries stop count, alpha interpolation, extension and geometry.
    let mode = u32(-encoded_mode) - 1u;
    let count = (mode & 3u) + 2u;
    var t: f32;
    if (mode & 32u) != 0u {
        let relative = floor(local) + vec2f(0.5) - gradient.xy;
        let angle = atan2(relative.y, relative.x);
        let orientation = select(1., -1., (mode & 16u) != 0u);
        t = fract((orientation * angle + gradient.z) / 6.28318530718);
    } else if (mode & 16u) != 0u {
        t = length(local - gradient.xy) * gradient.z;
    } else {
        t = dot(local, gradient.xy) + gradient.z;
    }
    if (mode & 8u) != 0u {
        t = 1. - abs(fract(t * 0.5) * 2. - 1.);
    } else if (mode & 64u) != 0u {
        t = fract(t);
    }
    var left = 0u;
    if count > 2u && t >= stops.y {
        left = 1u;
    }
    if count > 3u && t >= stops.z {
        left = 2u;
    }
    let a = colors[left];
    let b = colors[left + 1u];
    t = clamp((t - stops[left]) / (stops[left + 1u] - stops[left]), 0., 1.);
    let opacity = a.a + (b.a - a.a) * t;
    let straight = (a.rgb + (b.rgb - a.rgb) * t) * opacity;
    let premul = a.rgb * a.a * (1. - t) + b.rgb * b.a * t;
    let rgba = vec4f(clamp(select(straight, premul, (mode & 4u) != 0u), vec3f(0.), vec3f(opacity)), opacity);
    let mask_byte = round(alpha * 255.) / 255.;
    return floor(rgba * mask_byte * 255. + 0.5) / 255.;
}

fn image_uv_axis(value: f32, mode: f32) -> f32 {
    if mode < 0.5 {
        return clamp(value, -2., 3.);
    }
    if mode < 1.5 {
        return fract(value);
    }
    return 1. - abs(2. * fract(value * 0.5) - 1.);
}
fn bicubic(uv: vec2f, extend: vec2f, level: i32) -> vec4f {
    let size = vec2i(textureDimensions(glyph_atlas, level));
    // Pad extension is constant beyond the reconstruction halo. Bounding UV
    // before integer conversion also avoids overflow for extreme brush offsets.
    let p = clamp(uv, vec2f(-2.), vec2f(3.)) * vec2f(size) - 0.5;
    let base = vec2i(floor(p));
    let fraction = fract(p);
    var result = vec4f(0.);
    for(var y = -1; y <= 2; y++) {
        for(var x = -1; x <= 2; x++) {
            let weight = cubic_weight(f32(x) - fraction.x) * cubic_weight(f32(y) - fraction.y);
            result += textureLoad(
                    glyph_atlas,
                    vec2i(
                        image_coordinate(base.x + x, size.x, extend.x),
                        image_coordinate(base.y + y, size.y, extend.y),
                    ),
                    level,
                ) * weight;
        }
    }
    let alpha = clamp(result.a, 0., 1.);
    return vec4f(clamp(result.rgb, vec3f(0.), vec3f(alpha)), alpha);
}
fn sample_isolated_tile(local: vec2f, tile: vec4f) -> vec4f {
    let coord = vec2i(tile.xy) + vec2i(clamp(floor(local), vec2f(0.), tile.zw - 1.));
    return textureLoad(glyph_atlas, coord, 0);
}

fn image_uv(uv: vec2f, extend: vec2f, atlas_tile: vec4f) -> vec2f {
    if atlas_tile.z > 0. {
        return atlas_tile.xy + clamp(uv, vec2f(0.), vec2f(1.)) * atlas_tile.zw;
    }
    return vec2f(image_uv_axis(uv.x, extend.x), image_uv_axis(uv.y, extend.y));
}

fn sample_image(uv: vec2f, local: vec2f, extend: vec2f, tile: vec4f, quality: f32, lod: f32, levels: f32) -> vec4f {
    if quality < -1.5 {
        return sample_isolated_tile(local, tile);
    }
    if quality > 0.5 {
        let coords = image_uv(uv, extend, tile);
        let lower = i32(floor(lod));
        let upper = min(lower + 1, i32(max(levels, 1.)) - 1);
        let first = bicubic(coords, extend, lower);
        if upper != lower && fract(lod) > 0.0001 {
            return mix(first, bicubic(coords, extend, upper), fract(lod));
        }
        return first;
    }
    // Full textures with pad extension already use a clamp-to-edge sampler.
    // Atlases and periodic extension still need their original UV mapping.
    var coords = uv;
    if tile.z > 0. || any(extend != vec2f(0.)) {
        coords = image_uv(uv, extend, tile);
    }
    return textureSampleLevel(glyph_atlas, glyph_sampler, coords, select(lod, 0., quality < -0.5));
}

fn clip_coverage(world: vec2f, clip: vec4f, clip_params: vec4f, mask_rect: vec4f) -> f32 {
    var alpha = 1.;
    if clip_params.x > 1.5 {
        alpha = plico_analytic_clip_coverage(world, clip, mask_rect, clip_params.x);
        if alpha <= 0. || clip_params.x >= 3. {
            return alpha;
        }
    } else if clip_params.x > 0.5 {
        alpha = coverage(world - clip.xy, clip.zw, vec4f(0.));
        if alpha <= 0. {
            return 0.;
        }
    } else if clip_params.x >= 0. && (any(world < clip.xy) || any(world >= clip.xy + clip.zw)) {
        return 0.;
    }
    if clip_params.z != 0. {
        let m = mask_rect;
        if any(world < m.xy) || any(world >= m.xy + m.zw) {
            return 0.;
        }
        alpha *= plico_sample_clip_mask(clip_mask, clip_sampler, world - m.xy, m.zw, clip_params.z);
    }
    return alpha;
}
// Like MyGO's caster rectangle, remove the unblurred face in the shadow
// fragment. Interior pixels can skip the Gaussian entirely.
fn outer_shadow_coverage(p: vec2f, config: vec4f, gradient: vec4f, caster: vec4f) -> f32 {
    let outside = 1. - shadow_contour_coverage(p - caster.xy, caster.zw, config.y, config.w);
    if outside <= 0. {
        return 0.;
    }
    return outside * shadow_coverage(p - vec2f(gradient.x), gradient.zw, config.x, gradient.y, config.w);
}

@fragment
fn fs_main(input: Vertex) -> @location(0) vec4f {
    let world = (input.position.xy - frame.origin.zw) + frame.origin.xy;
    let clip_alpha = clip_coverage(world, input.clip, input.clip_params, input.mask_rect);
    if clip_alpha <= 0. {
        discard;
    }
    if input.config.z == OUTER_SHADOW {
        let alpha =
            input.color.a
            * outer_shadow_coverage(world - input.third_color.xy, input.config, input.gradient, input.border)
            * clip_alpha;
        return vec4f(input.color.rgb * alpha, alpha);
    }
    if input.config.z == 8. {
        let half_width = input.config.y;
        let covered = circular_arc_coverage(
                input.local - input.border.xy,
                input.border.z,
                half_width,
                input.gradient,
                input.config.w,
            );
        let alpha = input.color.a * covered * clip_alpha;
        return vec4f(input.color.rgb * alpha, alpha);
    }
    if input.config.z == 7. {
        let covered = elliptical_ring_coverage(input.local - input.size * 0.5, input.gradient, input.config.y);
        let alpha = input.color.a * covered * clip_alpha;
        return vec4f(input.color.rgb * alpha, alpha);
    }
    if input.config.z >= 6. {
        let hole = input.gradient;
        var covered = 0.;
        if all(hole.zw > vec2f(0.)) {
            if input.config.y > 0. {
                covered = shadow_coverage(
                        input.local - hole.xy,
                        hole.zw,
                        input.config.x,
                        input.config.y,
                        input.config.w,
                    );
            } else {
                covered = shadow_contour_coverage(input.local - hole.xy, hole.zw, input.config.x, input.config.w);
            }
        }
        let alpha = input.color.a * (1. - covered) * clip_alpha;
        return vec4f(input.color.rgb * alpha, alpha);
    }
    if input.config.z >= 5. {
        if input.config.y > 0. && input.gradient.y == 0. {
            let size = input.gradient.zw;
            let radius = clamp(input.config.x, 0., min(size.x, size.y) * 0.5);
            return contour_pixel(
                    input.local,
                    size,
                    radius,
                    input.config.w,
                    input.config.y,
                    input.color,
                    input.border,
                    input.clip_params.y < 0.,
                    clip_alpha,
                );
        }
        let alpha = input.color.a * shadow_coverage(
                input.local - vec2f(input.gradient.x),
                input.gradient.zw,
                input.config.x,
                input.gradient.y,
                input.config.w,
            ) * clip_alpha;
        return vec4f(input.color.rgb * alpha, alpha);
    }
    if input.config.z >= 4. {
        if input.config.x < 0. {
            let mask = sample_image(input.uv, input.local, vec2f(0.), input.border, -1., 0., 1.).r;
            let pixel = path_gradient_color(
                    array(input.color, input.color2, input.third_color, input.radii),
                    input.local,
                    input.gradient,
                    vec4f(input.config.y, input.gradient.w, input.clip_params.yw),
                    input.config.x,
                    mask,
                );
            return pixel * coverage(input.local, input.size, vec4f(0.)) * clip_alpha;
        }
        let sampled = sample_image(
                input.uv,
                input.local,
                input.gradient.xy,
                input.border,
                input.clip_params.w,
                input.config.x,
                input.color2.x,
            );
        let pixel = image_color(sampled, input.color2, input.color);
        return pixel * coverage(input.local, input.size, input.radii) * clip_alpha;
    }
    if input.config.z >= 2. {
        let glyph = textureSampleLevel(glyph_atlas, glyph_sampler, input.uv, 0.);
        if input.config.z >= 3. {
            return glyph * input.color.a * clip_alpha;
        }
        return vec4f(input.color.rgb * glyph.a * input.color.a, glyph.a * input.color.a) * clip_alpha;
    }
    let outer = coverage(input.local, input.size, input.radii);
    let width = min(input.config.y, min(input.size.x, input.size.y) * 0.5);
    var fill = input.color;
    // Flat fills carry identical gradient endpoints; skip both dot products.
    if any(input.gradient.xy != input.gradient.zw) || input.clip_params.y > 0.5 {
        let start = input.gradient.xy * input.size;
        let direction = (input.gradient.zw - input.gradient.xy) * input.size;
        let t = clamp(dot(input.local - start, direction) / max(dot(direction, direction), 0.000001), 0., 1.);
        fill = mix(input.color, input.color2, t);
        if input.clip_params.y > 0.5 {
            let a = vec4f(input.color.rgb * input.color.a, input.color.a);
            let b = vec4f(input.color2.rgb * input.color2.a, input.color2.a);
            let premultiplied = mix(a, b, t);
            fill = vec4f(premultiplied.rgb / max(premultiplied.a, 0.000001), premultiplied.a);
        }
    }
    if input.config.z > 0.5 {
        let uv = input.local / input.size;
        fill = plico_material(
                Material(uv, input.size, input.color, input.color2, frame.size_time_scale.z, input.config.w),
            );
    }
    if width <= 0. {
        // Borderless quads fill the whole outer coverage; no inner solve.
        let alpha = fill.a * outer;
        return vec4f(fill.rgb * alpha, alpha) * clip_alpha;
    }
    let inner_size = max(input.size - 2. * width, vec2f(0));
    var inner = 0.;
    if all(inner_size > vec2f(0)) {
        inner = coverage(input.local - vec2f(width), inner_size, max(input.radii - vec4f(width), vec4f(0.)));
    }
    if input.clip_params.y < 0. {
        return border_over_fill(fill, input.border, outer, max(outer - inner, 0.), clip_alpha);
    }
    let alpha = fill.a * inner;
    let border_alpha = input.border.a * max(outer - inner, 0.);
    return vec4f(fill.rgb * alpha + input.border.rgb * border_alpha, alpha + border_alpha) * clip_alpha;
}
