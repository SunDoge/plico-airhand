use super::*;

// MyGO charges roughly one 4096-pixel block per extra draw call. A split
// needs up to four strips, so omit a transparent core only when it is both
// substantial and at least a quarter of the quad it replaces.
const RING_SPLIT_MIN_PIXELS: u64 = 4096;

fn target_scissor(bounds: [f32; 4], origin: [f32; 2], size: [u32; 2]) -> Option<[u32; 4]> {
    let left = (bounds[0] - origin[0]).floor().max(0.) as u32;
    let top = (bounds[1] - origin[1]).floor().max(0.) as u32;
    let right = (bounds[2] - origin[0]).ceil().max(0.).min(size[0] as f32) as u32;
    let bottom = (bounds[3] - origin[1]).ceil().max(0.).min(size[1] as f32) as u32;
    if right > left && bottom > top {
        Some([left, top, right - left, bottom - top])
    } else {
        None
    }
}

pub(super) fn intersect_scissor(a: [u32; 4], b: [u32; 4]) -> Option<[u32; 4]> {
    let left = a[0].max(b[0]);
    let top = a[1].max(b[1]);
    let right = (a[0] + a[2]).min(b[0] + b[2]);
    let bottom = (a[1] + a[3]).min(b[1] + b[3]);
    if right > left && bottom > top {
        Some([left, top, right - left, bottom - top])
    } else {
        None
    }
}

/// Up to four target-relative strips around a transparent ring core.
pub(super) struct ScissorStrips {
    strips: [[u32; 4]; 4],
    len: usize,
    pub(super) core: [u32; 4],
}

impl ScissorStrips {
    pub(super) fn as_slice(&self) -> &[[u32; 4]] {
        &self.strips[..self.len]
    }
}

/// Plan strips where the fill/border shader may produce visible pixels.
/// Circular corner coverage is conservative: the omitted rectangle lies
/// inside the inner rounded shape.
pub(super) fn ring_scissors(
    quad: &Quad,
    size: [u32; 2],
    origin: [f32; 2],
) -> Option<ScissorStrips> {
    if quad.material
        || quad.shadow_hole.is_some()
        || quad.shadow_sigma != 0.
        || quad.shadow_smoothing != 0.
        || quad.border_width <= 0.
        || quad.border_color[3] <= 0.
        || quad.colors[0][3] != 0.
        || quad.colors[1][3] != 0.
    {
        return None;
    }
    let [x, y, width, height] = quad.rect;
    let radii = shrink_radii([width, height], quad.radii);
    let inner_radius = radii
        .into_iter()
        .map(|radius| (radius - quad.border_width).max(0.))
        .fold(0_f32, f32::max);
    // The pixel-area coverage fringe reaches half a pixel. Two pixels match
    // MyGO's conservative bandMargin and leave slack for fractional edges.
    let inset = quad.border_width + inner_radius + 2.;
    if width <= 2. * inset || height <= 2. * inset {
        return None;
    }
    split_around_core(
        quad,
        [x + inset, y + inset, x + width - inset, y + height - inset],
        size,
        origin,
    )
}

pub(super) fn coverage_ring_scissors(
    path: &crate::image::CoveragePath,
    size: [u32; 2],
    origin: [f32; 2],
) -> Option<ScissorStrips> {
    let [left, top, right, bottom] = path.image.transparent_center?;
    let [x, y, width, height] = path.quad.rect;
    if width != path.image.width as f32 || height != path.image.height as f32 {
        return None;
    }
    split_around_core(
        &path.quad,
        [
            x + left as f32,
            y + top as f32,
            x + right as f32,
            y + bottom as f32,
        ],
        size,
        origin,
    )
}

fn split_around_core(
    quad: &Quad,
    core: [f32; 4],
    size: [u32; 2],
    origin: [f32; 2],
) -> Option<ScissorStrips> {
    let [x, y, width, height] = quad.rect;
    let mut whole = [x - 1., y - 1., x + width + 1., y + height + 1.];
    if let Some([cx, cy, cw, ch]) = quad.clip {
        whole = [
            whole[0].max(cx),
            whole[1].max(cy),
            whole[2].min(cx + cw),
            whole[3].min(cy + ch),
        ];
    }
    let whole = target_scissor(whole, origin, size)?;
    let core =
        target_scissor(core, origin, size).and_then(|core| intersect_scissor(core, whole))?;
    let area = u64::from(core[2]) * u64::from(core[3]);
    let whole_area = u64::from(whole[2]) * u64::from(whole[3]);
    if area < RING_SPLIT_MIN_PIXELS || 4 * area < whole_area {
        return None;
    }
    let strips = outside_core(whole, core);
    (strips.len > 1).then_some(strips)
}

/// Reach of a continuous corner plus slack for its AA fringe.
pub(super) fn panel_inset(radius: f32) -> f32 {
    1.528665 * radius + 2.
}

/// As in MyGO's addOpaque, reserve a cheap replacement draw for fully
/// covered pixels. Integral sides leave only top and bottom AA strips.
pub(super) fn opaque_panel(panel: &Instance, area: [u32; 4]) -> Option<ScissorStrips> {
    let [x, y, w, h] = panel.rect;
    if panel.color[3] != 1.
        || panel.config[1] != 0.
        || panel.clip_params[0] > 1.
        || panel.clip_params[2] != 0.
        || x.fract() != 0.
        || w.fract() != 0.
        || panel.clip.iter().any(|v| v.fract() != 0.)
    {
        return None;
    }
    let [cx, cy, cw, ch] = panel.clip;
    let left = x.max(cx) as u32;
    let right = (x + w).min(cx + cw) as u32;
    let top = (y.floor() - 1.).max(cy) as u32;
    let bottom = ((y + h).ceil() + 1.).min(cy + ch) as u32;
    let whole = intersect_scissor(
        area,
        [
            left,
            top,
            right.checked_sub(left)?,
            bottom.checked_sub(top)?,
        ],
    )?;
    let inset = panel_inset(panel.config[0]);
    let start = ((y + inset).ceil() as u32).max(whole[1]);
    let end = (((y + h) - inset).floor() as u32).min(whole[1] + whole[3]);
    let height = end.checked_sub(start)?;
    if u64::from(whole[2]) * u64::from(height) < 16 * RING_SPLIT_MIN_PIXELS {
        return None;
    }
    Some(outside_core(whole, [whole[0], start, whole[2], height]))
}

/// Partition the pixels outside a contained rectangle into disjoint strips.
pub(super) fn outside_core(whole: [u32; 4], core: [u32; 4]) -> ScissorStrips {
    debug_assert_eq!(intersect_scissor(whole, core), Some(core));
    let [wx, wy, ww, wh] = whole;
    let [cx, cy, cw, ch] = core;
    let right = wx + ww;
    let bottom = wy + wh;
    let core_right = cx + cw;
    let core_bottom = cy + ch;
    let mut strips = ScissorStrips {
        strips: [[0; 4]; 4],
        len: 0,
        core,
    };
    for strip in [
        [wx, wy, ww, cy - wy],
        [wx, core_bottom, ww, bottom - core_bottom],
        [wx, cy, cx - wx, ch],
        [core_right, cy, right - core_right, ch],
    ] {
        if strip[2] > 0 && strip[3] > 0 {
            strips.strips[strips.len] = strip;
            strips.len += 1;
        }
    }
    strips
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_panel_keeps_fractional_ends_and_rejects_ambiguous_coverage() {
        let area = [0, 0, 640, 480];
        let panel = Instance {
            rect: [10., 4.25, 512., 440.],
            clip: [12., 6., 490., 460.],
            color: [1.; 4],
            config: [12., 0., 5., 1.],
            ..bytemuck::Zeroable::zeroed()
        };
        let split = opaque_panel(&panel, area).unwrap();
        assert_eq!(split.core, [12, 25, 490, 398]);
        assert_eq!(split.as_slice(), &[[12, 6, 490, 19], [12, 423, 490, 23]]);
        let inside = opaque_panel(&panel, [16, 60, 480, 160]).unwrap();
        assert!(inside.as_slice().is_empty());
        assert_eq!(inside.core, [16, 60, 480, 160]);
        for change in [
            (|p: &mut Instance| p.color[3] = 0.5) as fn(&mut Instance),
            |p| p.rect[0] += 0.5,
            |p| p.rect[2] += 0.5,
            |p| p.clip[1] += 0.25,
            |p| p.clip_params[0] = 2.,
            |p| p.clip_params[2] = 1.,
            |p| p.config[1] = 2.,
            |p| p.rect[1] = -500.,
        ] {
            let mut changed = panel;
            change(&mut changed);
            assert!(opaque_panel(&changed, area).is_none());
        }
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn opaque_panel_replay_matches_full_frame_at_both_ends_and_interior() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        for pipeline in renderer.pipelines.classes.iter() {
            pipeline.wait();
        }
        let size = [640, 480];
        let bg = [0.3, 0.5, 0.8, 0.7];
        for (top, height, calls) in [(4.25, 440., 3), (-5000.25, 156044., 1)] {
            let mut panel = Quad::new([10., top, 512., height], [0.2, 0.6, 0.9, 1.]);
            panel.radii = [12.; 4];
            panel.shadow_smoothing = 1.;
            panel.clip = Some([12., 6., 490., 460.]);
            let ink = Quad::new([96., 36., 260., 24.], [0.8, 0.1, 0.2, 0.6]);
            let draws = [crate::Draw::Quad(&panel), crate::Draw::Quad(&ink)];
            let expected = renderer.render_items(&draws, size, bg, 0.).unwrap();
            renderer.render_items(&[], size, bg, 0.).unwrap();
            let encoder = renderer
                .encode_frame_regions(
                    DrawSource::Borrowed(&draws),
                    size,
                    bg,
                    0.,
                    Some(&[[8, 3, 540, 470]]),
                )
                .unwrap();
            let actual = renderer.read_frame(encoder, size).unwrap();
            assert_eq!(renderer.batch_stats().fill_draw_calls, calls);
            assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
        }
    }

    #[test]
    fn large_border_only_quads_split_around_a_conservative_core() {
        let mut ring = Quad::new([10., 20., 1000., 700.], [0.; 4]);
        ring.radii = [40.; 4];
        ring.border_width = 2.;
        ring.border_color = [1.; 4];
        let strips = ring_scissors(&ring, [1200, 900], [0.; 2]).unwrap();
        assert_eq!(strips.len, 4);
        let shaded: u64 = strips
            .as_slice()
            .iter()
            .map(|strip| u64::from(strip[2]) * u64::from(strip[3]))
            .sum();
        assert!(shaded < 200_000, "split shades {shaded} pixels");
        assert!(ring_scissors(&ring, [64, 64], [0.; 2]).is_none());
    }

    #[test]
    fn filled_or_small_borders_do_not_pay_for_split_draws() {
        let mut ring = Quad::new([0., 0., 64., 64.], [0.; 4]);
        ring.border_width = 2.;
        ring.border_color = [1.; 4];
        assert!(ring_scissors(&ring, [64, 64], [0.; 2]).is_none());
        ring.rect = [0., 0., 1000., 700.];
        ring.colors = [[1., 0., 0., 0.01]; 2];
        assert!(ring_scissors(&ring, [1000, 700], [0.; 2]).is_none());
    }
}
