use super::{Instance, InstanceScissor};

// A solid panel starts a vertical span of known background pixels. Advance
// past every intervening draw, including its AA fringe. A matching fill
// only needs to cover the prefix that earlier content may have touched.
pub(super) struct SolidSpan {
    color: [f32; 4],
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
}

// Lower bound of the remaining untouched span. Axis-aligned rectangles
// have exact pixel-area coverage in shape_coverage.wgsl, so an integer
// separator ending at y cannot dirty the next scanline. Other primitives
// reserve their AA fringe. Don't infer bounds for transforms or effects.
fn painted_bottom(item: &Instance) -> f32 {
    let [_, y, _, h] = item.rect;
    if item.color[3] == 2. || item.config[2] == 1. || (item.config[2] == 0. && item.uv[2] != 0.) {
        f32::INFINITY
    } else if item.config[2] == 0.
        && item.config[1] == 0.
        && item.radii == [0.; 4]
        && y.fract() == 0.
        && h.fract() == 0.
    {
        y + h
    } else {
        y + h + 2.
    }
}

// Below the lowest painted pixel the render-pass clear is still intact.
pub(super) fn skip_clear_fills(batch: &mut super::PreparedInstances, clear: [f32; 4]) {
    let mut bottom = 0_f32;
    let mut write = 0;
    for read in 0..batch.instances.len() {
        let item = &batch.instances[read];
        let [x, y, w, h] = item.rect;
        if y >= bottom
            && w * h >= 16_384.
            && item.config[2] == 0.
            && item.config[1] == 0.
            && item.uv[2] == 0.
            && item.radii == [0.; 4]
            && item.color == clear
            && item.color2 == clear
            && !item.erases()
            && x.fract() == 0.
            && w.fract() == 0.
            && item.clip_params[0] <= 1.
            && SolidSpan::rectangular_samples(item)
        {
            continue;
        }
        bottom = bottom.max(painted_bottom(item));
        if write != read {
            batch.instances[write] = *item;
            batch.scissors[write] = batch.scissors[read];
        }
        write += 1;
    }
    batch.instances.truncate(write);
    batch.scissors.truncate(write);
}

impl SolidSpan {
    // Blending the same color over itself through a fractional clip can
    // still change the last bit on RGBA8. Only omit fully covered pixels.
    fn rectangular_samples(item: &Instance) -> bool {
        let [_, y, _, h] = item.rect;
        if y.fract() != 0.
            || h.fract() != 0.
            || item.clip_params[2] != 0.
            || item.clip.iter().any(|v| v.fract() != 0.)
        {
            return false;
        }
        let mode = item.clip_params[0];
        if mode <= 1. {
            return true;
        }
        if mode < 3. {
            return false;
        }
        let [cx, cy, cw, ch] = item.mask_rect;
        let reach = (mode - 3.) * 1.528665 + 1.;
        mode - 3. < cw.min(ch) * 0.5
            && cx.fract() == 0.
            && cw.fract() == 0.
            && y >= cy + reach
            && y + h <= cy + ch - reach
    }

    pub(super) fn keep(
        span: &mut Option<Self>,
        item: &Instance,
        scissor: &mut InstanceScissor,
        size: [u32; 2],
    ) -> bool {
        let [x, y, w, h] = item.rect;
        if item.color[3] == 2. || item.config[2] == 1. {
            *span = None;
            return true;
        }
        // Avoid extra checks and scissor changes for small decorations.
        if w * h >= 16_384.
            && item.color[3] == 1.
            && !item.erases()
            && item.config[1] == 0.
            && item.color == item.color2
            && x.fract() == 0.
            && w.fract() == 0.
        {
            if item.config[2] == 5.
                && item.gradient[1] == 0.
                && item.clip_params[0] <= 1.
                && item.clip_params[2] == 0.
                && scissor.bounds().is_none()
            {
                let [cx, cy, cw, ch] = item.clip;
                // Between the continuous corners the contour shader uses
                // exact rectangular coverage. Stay clear of both ends.
                let inset = super::ring::panel_inset(item.config[0]);
                *span = Some(Self {
                    color: item.color,
                    left: x.max(cx.ceil()),
                    right: (x + w).min((cx + cw).floor()),
                    top: (y + inset).max(cy + 1.),
                    bottom: (y + h - inset).min(cy + ch - 1.),
                });
                return true;
            }
            if let Some(base) = span.as_ref()
                && item.config[2] == 0.
                && item.uv[2] == 0.
                && item.radii == [0.; 4]
                && item.color == base.color
                && x >= base.left
                && x + w <= base.right
                && y + h + 1. <= base.bottom
                && y + h > base.top
                && Self::rectangular_samples(item)
                && scissor.bounds().is_none()
            {
                if y >= base.top {
                    return false;
                }
                *scissor =
                    InstanceScissor::Bounds([0, 0, size[0], (base.top.ceil() as u32).min(size[1])]);
                return true;
            }
        }
        if let Some(base) = span {
            base.top = base.top.max(painted_bottom(item));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DrawSource, Quad, Renderer};

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn clear_fills_skip_only_untouched_aligned_pixels() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let size = [512, 160];
        let color = [0.2, 0.4, 0.8, 1.];
        let panel = Quad::new([0., 0., 512., 160.], color);
        let rule = Quad::new([0., 31., 512., 1.], [1., 0., 0., 1.]);
        let row = Quad::new([0., 32., 512., 64.], color);
        let mut rounded = row;
        rounded.radii = [12.; 4];
        let mut clipped = row;
        clipped.clip = Some([0., 32.5, 512., 60.]);
        clipped.clip_antialias = true;
        let mut fractional = row;
        fractional.rect[1] += 0.25;
        let mut overlap = rule;
        overlap.rect[1] += 0.25;
        let ink = Quad::new([30., 48., 96., 8.], [0., 1., 0., 1.]);
        for (separator, fill, count) in [
            (rule, row, 2),
            (rule, rounded, 3),
            (rule, clipped, 3),
            (rule, fractional, 3),
            (overlap, row, 3),
        ] {
            let items = [&panel, &separator, &fill, &ink].map(crate::Draw::Quad);
            renderer.force_no_occlusion_culling(true);
            let expected = renderer.render_items(&items, size, [0.; 4], 0.).unwrap();
            renderer.force_no_occlusion_culling(false);
            let actual = renderer.render_items(&items, size, [0.; 4], 0.).unwrap();
            assert_eq!(renderer.batch_stats.instances, count);
            assert!(actual == expected, "clear fill changed rendered pixels");
        }
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn panel_replay_distinguishes_touching_and_overlapping_separators() {
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let size = [512, 192];
        let bg = [0., 0., 0., 1.];
        let color = [0.2, 0.4, 0.8, 1.];
        let mut panel = Quad::new([8., 4., 496., 184.], color);
        panel.radii = [16.; 4];
        panel.shadow_smoothing = 1.;
        let row = Quad::new([8., 64., 496., 64.], color);
        for (y, count) in [(63., 2), (63.25, 3), (64., 3)] {
            let rule = Quad::new([8., y, 496., 1.], [1., 0., 0., 1.]);
            let draws = [&panel, &rule, &row].map(crate::Draw::Quad);
            let expected = renderer.render_items(&draws, size, bg, 0.).unwrap();
            let encoder = renderer
                .encode_frame_regions(
                    DrawSource::Borrowed(&draws),
                    size,
                    bg,
                    0.,
                    Some(&[[0, 0, 512, 192]]),
                )
                .unwrap();
            let actual = renderer.read_frame(encoder, size).unwrap();
            assert!(actual == expected, "mismatched separator at y={y}");
            assert_eq!(renderer.batch_stats.instances, count, "separator at y={y}");
        }
    }

    #[test]
    #[ignore = "requires a working wgpu adapter"]
    fn matching_row_fills_respect_intervening_ink_and_panel_coverage() {
        let size = [512, 320];
        let bg = [0., 0., 0., 1.];
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let color = [0.2, 0.4, 0.8, 1.];
        let mut panel = Quad::new([8., 5.25, 496., 300.], color);
        panel.radii = [16.; 4];
        panel.shadow_smoothing = 1.;
        let first = Quad::new([8., 48., 496., 48.], color);
        let ink = Quad::new([20., 105., 200., 30.25], [1., 0., 0., 1.]);
        let mut next = Quad::new([8., 128., 496., 48.], color);
        next.clip = Some([8., 128., 496., 48.]);
        next.clip_radii = [12.; 4];
        let mut interior = Quad::new([8., 180., 496., 48.], color);
        interior.clip = Some([8., 32., 496., 240.]);
        interior.clip_radii = [-16.; 4];
        interior.clip_contour = Some([8., 6.25, 496., 300.]);
        let overlap = Quad::new([120., 172., 80., 18.5], [0., 1., 0., 1.]);
        let bottom = Quad::new([8., 268., 496., 48.], color);
        let mut translucent = panel;
        translucent.colors[0][3] = 0.5;
        translucent.colors[1][3] = 0.5;
        let mut clipped = panel;
        clipped.clip = Some([20., 0., 440., 320.]);
        let mut fractional = panel;
        fractional.rect[0] += 0.5;
        for (base, count) in [(panel, 6), (translucent, 7), (clipped, 7), (fractional, 7)] {
            let draws =
                [&base, &first, &ink, &next, &overlap, &interior, &bottom].map(crate::Draw::Quad);
            let expected = renderer.render_items(&draws, size, bg, 0.).unwrap();
            let encoder = renderer
                .encode_frame_regions(
                    DrawSource::Borrowed(&draws),
                    size,
                    bg,
                    0.,
                    Some(&[[0, 0, 512, 320]]),
                )
                .unwrap();
            let actual = renderer.read_frame(encoder, size).unwrap();
            assert_eq!(renderer.batch_stats.instances, count);
            if let Some(i) = actual.iter().zip(&expected).position(|(a, b)| a != b) {
                panic!(
                    "draws={count}, mismatch at {},{}: {} != {}",
                    i / 4 % 512,
                    i / 4 / 512,
                    actual[i],
                    expected[i]
                );
            }
        }
    }
}
