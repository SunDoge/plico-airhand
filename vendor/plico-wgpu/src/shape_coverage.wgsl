// Per-corner radius: top-left, top-right, bottom-right, bottom-left, selected
// by the point's quadrant. The CPU shrinks overlapping adjacent corners first.
fn plico_clip_corner_radius(p: vec2f, size: vec2f, radii: vec4f) -> f32 {
    let top = select(radii.x, radii.y, p.x >= size.x * 0.5);
    let bottom = select(radii.w, radii.z, p.x >= size.x * 0.5);
    return select(bottom, top, p.y < size.y * 0.5);
}
fn plico_clip_round_rect_distance(p: vec2f, size: vec2f, radii: vec4f) -> f32 {
    // Most controls share one radius; skip the per-corner quadrant selects
    // and only evaluate them for explicitly asymmetric boxes.
    var radius = radii.x;
    if any(radii != vec4f(radii.x)) {
        radius = plico_clip_corner_radius(p, size, radii);
    }
    let r = clamp(radius, 0., min(size.x, size.y) * 0.5);
    let q = abs(p - size * 0.5) - size * 0.5 + r;
    return length(max(q, vec2f(0))) + min(max(q.x, q.y), 0.) - r;
}
fn plico_shape_coverage(p: vec2f, size: vec2f, radii: vec4f) -> f32 {
    if all(radii <= vec4f(0.)) {
        // Exact pixel-area coverage for an axis-aligned rectangle, including corners.
        let c = clamp(min(size, p + 0.5) - max(vec2f(0), p - 0.5), vec2f(0), vec2f(1));
        return c.x * c.y;
    }
    return clamp(0.5 - plico_clip_round_rect_distance(p, size, radii), 0., 1.);
}

// Continuous-corner field and Illinois inverse adapted from MyGO
// internal/gpu/metal/shader.metal at ee3d4bd9 (MIT), Copyright 2026 MyGo
// contributors. See ../third_party/mygo-LICENSE.
fn shadow_corner_curve(len: f32, rho: f32) -> f32 {
    let polynomial = (((-0.926054 * rho + 3.15601) * rho - 3.64122) * rho + 1.26803) * rho + 0.268531;
    return len + 1. - 1. / (1. - rho * rho * min(len, 1.) * polynomial);
}

// When the corner fits, the default smoothing has no circular blend.
fn continuous_field(p: vec2f, half_size: vec2f, extent: f32) -> f32 {
    let u = half_size - abs(p);
    let edge = -min(u.x, u.y);
    if u.x >= extent || u.y >= extent {
        return edge;
    }
    let a = vec2f(1.) - u / extent;
    let high = max(a.x, a.y);
    if high <= 0. {
        return edge;
    }
    let curve = shadow_corner_curve(length(a), min(a.x, a.y) / high);
    return max(edge, extent * (curve - 1.));
}

fn shadow_contour_field(p: vec2<f32>, size: vec2<f32>, radius: f32, smoothing: f32) -> f32 {
    let u = size * 0.5 - abs(p);
    let edge = -min(u.x, u.y);
    if radius <= 0.0 {
        return edge;
    }
    let extent = 1.528665 * radius;
    var circular = edge;
    if u.x < radius && u.y < radius {
        circular = max(circular, length(max(vec2<f32>(radius) - u, vec2<f32>(0.0))) - radius);
    }
    if smoothing <= 0.0 || radius >= min(size.x, size.y) * 0.5 {
        // Fully rounded controls remain true circles/capsules.
        return circular;
    }
    var continuous = edge;
    if u.x < extent && u.y < extent {
        let a = max(vec2<f32>(1.0) - u / extent, vec2<f32>(0.0));
        let len = length(a);
        let high = max(a.x, a.y);
        var rho = 0.0;
        if high > 0.0 {
            rho = min(min(a.x, a.y) / high, 1.0);
        }
        let curve = shadow_corner_curve(len, rho);
        let q = max(a * 1.528665 - vec2<f32>(0.528665), vec2<f32>(0.0));
        let circle = length(q) * 0.654166 + 0.345834;
        let clamp_xy = clamp((vec2<f32>(1.528665) - size / (2.0 * radius)) / 0.528665, vec2<f32>(0.0), vec2<f32>(1.0));
        let effective = mix(extent, radius, max(clamp_xy.x, clamp_xy.y));
        var direction = -1.0;
        if a.y > a.x {
            direction = 1.0;
        }
        let weight = clamp(0.5 - direction + direction * rho, 0.0, 1.0);
        let fx = mix(curve, circle, clamp_xy.x);
        let fy = mix(curve, circle, clamp_xy.y);
        continuous = max(edge, min(max(effective - u.x, effective - u.y), 0.0) + extent * (mix(fx, fy, weight) - 1.0));
    }
    return mix(circular, continuous, smoothing);
}

fn shadow_contour_coverage(p: vec2f, size: vec2f, r: f32, smoothing: f32) -> f32 {
    if smoothing <= 0. || r >= min(size.x, size.y) * 0.5 {
        return plico_shape_coverage(p, size, vec4f(r));
    }
    // Straight edges and the interior are exact rectangles. Only corner
    // pixels need five implicit-field evaluations for normalised antialiasing.
    let inset = min(p, size - p);
    if inset.x >= 1.528665 * r + 0.25 || inset.y >= 1.528665 * r + 0.25 {
        return plico_shape_coverage(p, size, vec4f(0.));
    }
    let centered = p - size * 0.5;
    // Select the compact field once for all five antialiasing samples.
    let half_size = size * 0.5;
    let extent = 1.528665 * r;
    if smoothing == 1. && extent <= min(half_size.x, half_size.y) {
        let value = continuous_field(centered, half_size, extent);
        let dx = continuous_field(centered + vec2f(0.25, 0.), half_size, extent)
            - continuous_field(centered - vec2f(0.25, 0.), half_size, extent);
        let dy = continuous_field(centered + vec2f(0., 0.25), half_size, extent)
            - continuous_field(centered - vec2f(0., 0.25), half_size, extent);
        return clamp(0.5 - value / max(length(vec2f(dx, dy)) * 2., 0.00001), 0., 1.);
    }
    let value = shadow_contour_field(centered, size, r, smoothing);
    let dx = shadow_contour_field(centered + vec2f(0.25, 0.), size, r, smoothing)
        - shadow_contour_field(centered - vec2f(0.25, 0.), size, r, smoothing);
    let dy = shadow_contour_field(centered + vec2f(0., 0.25), size, r, smoothing)
        - shadow_contour_field(centered - vec2f(0., 0.25), size, r, smoothing);
    return clamp(0.5 - value / max(length(vec2f(dx, dy)) * 2., 0.00001), 0., 1.);
}

// Decode the crop and contour once. Both clipped and unclipped continuous
// boxes use the same field evaluator, and only pixels near curved corners
// reach that code. Interior pixels have exact coverage of one.
fn plico_analytic_clip_coverage(world: vec2f, clip: vec4f, data: vec4f, mode: f32) -> f32 {
    let split = mode >= 3.;
    let contour = select(clip, data, split);
    let point = world - contour.xy;
    var radius = mode - 3.;
    var crop = 1.;
    if split {
        crop = plico_shape_coverage(world - clip.xy, clip.zw, vec4f(0.));
        if crop <= 0. {
            return 0.;
        }
    } else {
        if all(data >= vec4f(0.)) {
            return plico_shape_coverage(point, contour.zw, data);
        }
        radius = -plico_clip_corner_radius(point, contour.zw, data);
        if radius <= 0. {
            return plico_shape_coverage(point, contour.zw, data);
        }
    }

    let inset = min(point, contour.zw - point);
    let reach = 1.528665 * radius + 0.25;
    if (inset.x >= reach || inset.y >= reach) && radius < min(contour.z, contour.w) * 0.5 {
        if all(inset >= vec2f(0.5)) {
            return crop;
        }
        return crop * plico_shape_coverage(point, contour.zw, vec4f(0.));
    }
    return crop * shadow_contour_coverage(point, contour.zw, radius, 1.);
}
