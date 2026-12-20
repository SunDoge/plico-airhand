use super::*;

fn visit_images(items: DrawSource<'_>, visit: &mut impl FnMut(u64)) {
    let draws = match items {
        DrawSource::Prepared(scene) => return scene.visit_image_sources(visit),
        DrawSource::Borrowed(draws) => draws,
    };
    for draw in draws {
        match draw {
            crate::Draw::Image(image)
            | crate::Draw::PositionedGlyph(crate::image::PositionedGlyph(image)) => {
                visit(image.image.data.id());
            }
            crate::Draw::CoveragePath(image) => visit(image.image.data.id()),
            crate::Draw::SetMask(mask) => visit(mask.image.data.id()),
            crate::Draw::SetCoverage(mask) => visit(mask.image.data.id()),
            crate::Draw::Layer(layer) => layer.scene.visit_image_sources(visit),
            _ => {}
        }
    }
}

fn visit_effects(items: DrawSource<'_>, visit: &mut impl FnMut(&plico_renderer::ShaderEffect)) {
    let draws = match items {
        DrawSource::Prepared(scene) => return scene.visit_effect_sources(visit),
        DrawSource::Borrowed(draws) => draws,
    };
    for draw in draws {
        match draw {
            crate::Draw::Effect(effect, _) => visit(effect),
            crate::Draw::Layer(layer) => layer.scene.visit_effect_sources(visit),
            _ => {}
        }
    }
}
impl Renderer {
    pub(super) fn begin_image_frame(&mut self, items: DrawSource<'_>) -> bool {
        let snapshot = match items {
            DrawSource::Prepared(scene) => scene.image_source_snapshot(),
            DrawSource::Borrowed(_) => None,
        };
        let unchanged = self.images.begin_frame(snapshot);
        if !unchanged {
            visit_images(items, &mut |image| self.images.retain_source(image));
        }
        unchanged
    }

    pub(super) fn prepare_effect_frame(&mut self, items: DrawSource<'_>) -> Result<()> {
        self.frame_effect_draws = 0;
        self.frame_effect_bytes = 0;
        if let Some(effects) = &mut self.effects {
            effects.begin_frame();
        }
        // Ordinary applications without WGSL surfaces do not traverse another
        // copy of the draw graph just to maintain an unused effect cache.
        if self
            .effects
            .as_ref()
            .is_none_or(|effects| effects.resource_stats().0 == 0)
        {
            return Ok(());
        }
        let mut bytes = 0_u64;
        let mut count = 0;
        let mut invalid = false;
        let limit = self.device.limits().max_texture_dimension_2d;
        visit_effects(items, &mut |effect| {
            let [w, h] = effect.physical_size();
            bytes = bytes.saturating_add(u64::from(w) * u64::from(h) * 4);
            count += 1;
            invalid |= w == 0 || h == 0 || u32::from(w) > limit || u32::from(h) > limit;
            if let Some(effects) = &mut self.effects {
                effects.retain_effect(effect);
            }
        });
        if invalid || count > 256 || bytes > 128 * 1024 * 1024 {
            return Err(Error::InvalidInput {
                reason: "WGSL surfaces exceed GPU dimensions, 256 draws or 128 MiB".into(),
            });
        }
        Ok(())
    }
    pub(super) fn render_effect(
        &mut self,
        effect: &plico_renderer::ShaderEffect,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<std::rc::Rc<crate::image::GpuImage>> {
        let [w, h] = effect.physical_size();
        self.frame_effect_draws += 1;
        self.frame_effect_bytes = self
            .frame_effect_bytes
            .saturating_add(u64::from(w) * u64::from(h) * 4);
        let limit = self.device.limits().max_texture_dimension_2d;
        if w == 0
            || h == 0
            || u32::from(w) > limit
            || u32::from(h) > limit
            || self.frame_effect_draws > 256
            || self.frame_effect_bytes > 128 * 1024 * 1024
        {
            return Err(Error::InvalidInput {
                reason: "WGSL surfaces exceed GPU dimensions, 256 draws or 128 MiB".into(),
            });
        }
        let effects = self.effects.get_or_insert_with(|| {
            let mut effects = crate::shader::ShaderRenderer::new(&self.device);
            effects.begin_frame();
            effects
        });
        effects.render_image(effect, &self.device, encoder, &self.atlas_texture.layout)
    }
    /// Positioned-text cache: faces, unique retained source bytes, raster
    /// entries and raster/position payload bytes. Source bytes may be shared
    /// file mappings; this is not process RSS or newly allocated memory.
    pub fn positioned_glyph_cache_stats(&self) -> (usize, usize, usize, usize) {
        self.glyphs.borrow().stats()
    }

    #[cfg(any(
        all(
            feature = "system-text",
            any(target_os = "linux", target_os = "macos", target_os = "windows")
        ),
        all(feature = "web", target_arch = "wasm32"),
    ))]
    pub(crate) fn install_positioned_ink_measurer(&self, text: &mut plico_renderer::TextContext) {
        let glyphs = std::rc::Rc::downgrade(&self.glyphs);
        text.set_positioned_ink_measurer(move |command| {
            glyphs.upgrade()?.borrow_mut().measure_ink(command)
        });
    }
    /// Drop native positioned-font and bitmap caches; retained scenes can still
    /// own already prepared bitmap resources.
    pub fn trim_positioned_glyph_cache(&mut self) {
        self.positioned_glyph_atlas = None;
        self.positioned_glyph_atlas_height = crate::positioned_glyph_atlas::INITIAL_HEIGHT;
        #[cfg(not(target_arch = "wasm32"))]
        {
            *self.glyphs.borrow_mut() = Default::default();
        }
    }
    /// Live effect targets, pixel payload and cached pipelines.
    pub fn effect_cache_stats(&self) -> (usize, u64, usize) {
        self.effects
            .as_ref()
            .map_or((0, 0, 0), |effects| effects.resource_stats())
    }
    /// Discard derived effect resources while preserving final retained pixels.
    pub fn trim_effect_cache(&mut self) {
        self.effects = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_fixture::{render_against, render_full};
    use kurbo::Affine;
    use plico_renderer::{Scene, ShaderEffectId, ShaderEffectSource, TextContext};

    #[plico_test::gpu]
    fn visible_idle_keeps_glass_pipeline_without_holding_surface_resources(mut renderer: Renderer) {
        let mut text = TextContext::new();
        let mut paint = plico_renderer::widget::PaintContext::new(48., 32., 1., &mut text);
        let source =
            ShaderEffectSource::with_backdrop(plico_renderer::shader::LIQUID_GLASS_WGSL, true)
                .unwrap()
                .with_backdrop_prefilter(Some(10.))
                .unwrap()
                .with_builtin(Some(plico::ShaderBuiltin::LiquidGlass))
                .unwrap();
        let mut values = [0.; 20];
        values[0] = 8.;
        values[13] = 1.;
        paint.draw_shader_effect(ShaderEffectId::new(), source, 0., values.into());
        let scene = paint.finish();
        let draw = |renderer: &mut Renderer| {
            render_against(renderer, &scene, [48, 32], [0.25, 0., 0.5, 1.])
        };
        let pixels = draw(&mut renderer);
        assert_eq!(renderer.effect_cache_stats().2, 1);
        renderer.trim_derived_caches(true).unwrap();
        assert_eq!(renderer.effect_cache_stats(), (0, 0, 1));
        assert_eq!(
            renderer.effects.as_ref().unwrap().direct_uniform_stats().0,
            0
        );
        #[cfg(all(feature = "profiling", feature = "surface"))]
        crate::window_profile::take_pipeline_ms();
        assert_eq!(draw(&mut renderer), pixels);
        #[cfg(all(feature = "profiling", feature = "surface"))]
        assert_eq!(crate::window_profile::take_pipeline_ms(), 0.);
        renderer.trim_caches().unwrap();
        assert_eq!(renderer.effect_cache_stats(), (0, 0, 0));
    }

    #[plico_test::gpu]
    fn backdrop_views_keep_their_array_layer_and_mip_range() {
        use crate::backdrop_pool::{Kind, Pool};

        let renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut pool = Pool::default();
        let entry = pool.acquire(&renderer.device, [16; 2], 2, 3, Kind::Array);
        let left = entry.sampled_view(0, 3);
        let right = entry.sampled_view(1, 3);
        assert_ne!(left, right);
        pool.prepare_frame(&Default::default(), &mut Vec::new());
        pool.start_encoding();
        let entry = pool.acquire(&renderer.device, [16; 2], 2, 3, Kind::Array);
        assert_eq!(entry.sampled_view(0, 3), left);
        assert_eq!(entry.sampled_view(1, 3), right);
        let reduced = entry.sampled_view(1, 2);
        assert_ne!(reduced, right);
        assert_eq!(entry.sampled_view(1, 2), reduced);
        assert_eq!(entry.sampled_view(0, 3), left);
        pool.prepare_frame(&Default::default(), &mut Vec::new());
        pool.start_encoding();
        let replacement = pool.acquire(&renderer.device, [32; 2], 2, 3, Kind::Array);
        assert_ne!(replacement.sampled_view(0, 3), left);
    }

    #[plico_test::gpu]
    fn backdrop_pool_never_carries_unsubmitted_captures() {
        use crate::backdrop_gaussian::ReadKey;
        use crate::backdrop_pool::{Kind, Pool, SnapshotKey};

        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut text = TextContext::new();
        let mut paint = plico_renderer::widget::PaintContext::new(16., 16., 1., &mut text);
        let id = ShaderEffectId::new();
        let source = ShaderEffectSource::with_backdrop(
            "fn plico_effect(uv:vec2f)->vec4f {return plico_backdrop_at(uv);}",
            true,
        )
        .unwrap();
        paint.draw_shader_effect(id, source, 0., [].into());
        let size = [16; 2];
        let prepared = renderer.prepare_scene(&paint.finish(), size).unwrap();
        let crate::Draw::Effect(effect, quad) = prepared.draw_iter().next().unwrap() else {
            panic!("expected a backdrop effect");
        };
        let region = [0, 0, 16, 16];
        let read = ReadKey {
            command: 0,
            rect: quad.rect,
            sampling: crate::renderer::backdrop::BackdropSampling::new(effect),
            capture_region: region,
            size,
            unchanged_region: Some(region),
        };
        let reads = [(id, Some(read))].into_iter().collect();
        let key = SnapshotKey::from_read(id, Some(read), 1);
        let wrong_levels = SnapshotKey::from_read(id, Some(read), 2).unwrap();
        let mut pool = Pool::default();
        for submitted in [false, true] {
            pool.acquire(&renderer.device, size, 1, 1, Kind::Single)
                .retain_snapshots(std::iter::once(key));
            if submitted {
                pool.commit_frame();
            }
            let expected: &[usize] = if submitted { &[read.command] } else { &[] };
            for _ in 0..2 {
                let mut retained = Vec::new();
                pool.prepare_frame(&reads, &mut retained);
                assert_eq!(retained, expected);
            }
            pool.start_encoding();
            assert_eq!(pool.has_snapshot(key.unwrap()), submitted);
            assert!(pool.reuse_snapshot(wrong_levels).is_none());
        }
    }

    #[plico_test::gpu]
    fn backdrop_uniforms_stay_distinct_across_pages_and_frames() {
        let source = ShaderEffectSource::with_backdrop(
            "fn plico_effect(uv:vec2f)->vec4f {
                let c = plico_backdrop_at(uv);
                return vec4f(c.r, plico.values[0].x, c.b, c.a);
            }",
            true,
        )
        .unwrap();
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        let mut text = TextContext::new();
        let ids: [_; 32] = std::array::from_fn(|_| ShaderEffectId::new());
        let size = [256, 128];
        for phase in [0, 1, 1, 0] {
            let mut scene = Scene::new();
            let green = |index: usize| index as u8 * 7 + phase * u8::from(index.is_multiple_of(3));
            for (index, id) in ids.into_iter().enumerate() {
                let mut paint = plico_renderer::widget::PaintContext::new(16., 16., 1., &mut text);
                paint.draw_shader_effect(
                    id,
                    source.clone(),
                    0.,
                    [f32::from(green(index)) / 255.].into(),
                );
                scene.append_scene(
                    paint.finish(),
                    Affine::translate((
                        (index % 8) as f64 * 32. + 8.,
                        (index / 8) as f64 * 32. + 8.,
                    )),
                );
            }
            let pixels = render_against(&mut renderer, &scene, size, [0.25, 0., 0.5, 1.]);
            for index in 0..32 {
                let offset = ((index / 8 * 32 + 16) * size[0] as usize + index % 8 * 32 + 16) * 4;
                assert_eq!(&pixels[offset..offset + 4], &[64, green(index), 128, 255]);
            }
        }
    }

    #[plico_test::gpu]
    fn backdrop_binding_paths_preserve_pixels_and_reuse() {
        check_backdrop_bindings(None, false, 32);
        check_backdrop_bindings(Some(8.), false, 32);
        for panes in [32, 256] {
            check_backdrop_bindings(Some(8.), true, panes);
        }
    }

    fn check_backdrop_bindings(prefilter: Option<f32>, clean_inputs: bool, panes: u32) {
        let spacing = if prefilter.is_some() { 64 } else { 32 };
        let columns = if panes <= 32 { 8 } else { 16 };
        let size = [spacing * columns, spacing * panes.div_ceil(columns)];
        let lod = if prefilter.is_some() { 3. } else { 0. };
        let mut text = TextContext::new();
        let source = ShaderEffectSource::with_backdrop(
            "fn plico_effect(uv:vec2f)->vec4f {
                let c = plico_backdrop_at_lod(uv, plico.values[0].x);
                return vec4f(c.b, plico.resolution_time_scale.z, c.r, c.a);
            }",
            true,
        )
        .unwrap()
        .with_backdrop_prefilter(prefilter)
        .unwrap();
        let ids: Vec<_> = (0..panes).map(|_| ShaderEffectId::new()).collect();
        let scenes = [0., 0.25].map(|time| {
            let mut scene = Scene::new();
            for (index, &id) in (0..panes).zip(&ids) {
                let mut paint = plico_renderer::widget::PaintContext::new(16., 16., 1., &mut text);
                paint.draw_shader_effect(id, source.clone(), time, [lod].into());
                scene.append_scene(
                    paint.finish(),
                    Affine::translate((
                        f64::from(index % columns * spacing) + 8.,
                        f64::from(index / columns * spacing) + 8.,
                    )),
                );
            }
            scene
        });
        for (separate, animated) in [(false, false), (true, false), (false, true)] {
            if clean_inputs && !animated && !separate {
                continue;
            }
            let animated = animated || clean_inputs;
            let mut renderer = pollster::block_on(Renderer::new()).unwrap();
            renderer.force_separate_backdrops(separate);
            for frame in 0..4 {
                let red_changes = !clean_inputs && frame % 2 == 1;
                let red = if red_changes { 0.5 } else { 0.25 };
                let scene = &scenes[usize::from(animated) * (frame % 2)];
                let plan = renderer
                    .plan_scene_frame(scene, size, [red, 0., 0.75, 1.], clean_inputs)
                    .unwrap();
                let commands = renderer.encode_scene_plan(plan).unwrap();
                let pixels = renderer.read_frame(commands, size).unwrap();
                let expected = [
                    191,
                    64 * u8::from(animated) * (frame % 2) as u8,
                    64 + 64 * u8::from(red_changes),
                    255,
                ];
                for index in 0..panes {
                    let x = index % columns * spacing + 16;
                    let y = index / columns * spacing + 16;
                    let offset = ((y * size[0] + x) * 4) as usize;
                    assert_eq!(&pixels[offset..offset + 4], &expected);
                }
                let stats = renderer.batch_stats();
                if !clean_inputs || frame == 0 {
                    assert_eq!(stats.backdrop_copies, u64::from(panes));
                    if prefilter.is_some() {
                        assert!(stats.backdrop_mip_passes > 0);
                        assert_eq!(stats.backdrop_textures == u64::from(panes), separate);
                    }
                }
                if clean_inputs && frame > 0 {
                    assert_eq!(stats.backdrop_copies, 0);
                }
            }
        }
    }

    #[plico_test::gpu]
    fn fixed_gaussian_backdrops_match_full_replay() {
        for (clean_inputs, varied_underlay) in [(true, false), (false, false), (false, true)] {
            check_fixed_gaussian_snapshots(clean_inputs, varied_underlay);
        }
    }

    fn check_fixed_gaussian_snapshots(clean_inputs: bool, varied_underlay: bool) {
        let source =
            ShaderEffectSource::with_backdrop(plico_renderer::shader::LIQUID_GLASS_WGSL, true)
                .unwrap()
                .with_backdrop_prefilter(Some(10.))
                .unwrap()
                .with_builtin(Some(plico::ShaderBuiltin::LiquidGlass))
                .unwrap();
        let mut text = TextContext::new();
        for (columns, rows) in [(8, 4), (16, 16)] {
            let spacing = 48;
            let size = [columns * spacing, rows * spacing];
            let panes = columns * rows;
            let ids: Vec<_> = (0..panes).map(|_| ShaderEffectId::new()).collect();
            let scenes = [2., 8.].map(|radius| {
                let mut scene = Scene::new();
                if varied_underlay {
                    for index in 0..panes {
                        let x = f64::from(index % columns * spacing + 8);
                        let y = f64::from(index / columns * spacing + 8);
                        scene.fill_shape(
                            peniko::Color::from_rgb8((index * 73) as u8, (index * 17) as u8, 190),
                            &kurbo::Rect::new(x, y, x + 18., y + 18.),
                        );
                    }
                }
                for (index, &id) in (0..panes).zip(&ids) {
                    let mut paint =
                        plico_renderer::widget::PaintContext::new(16., 16., 1., &mut text);
                    paint.draw_shader_effect(id, source.clone(), 0., [radius].into());
                    scene.append_scene(
                        paint.finish(),
                        Affine::translate((
                            f64::from(index % columns * spacing + 12),
                            f64::from(index / columns * spacing + 12),
                        )),
                    );
                }
                scene
            });
            let backgrounds = [
                [0.12, 0.32, 0.75, 1.],
                [if clean_inputs { 0.12 } else { 0.40 }, 0.32, 0.75, 1.],
            ];
            let mut reference = pollster::block_on(Renderer::new()).unwrap();
            let expected = [0, 1].map(|phase| {
                render_against(&mut reference, &scenes[phase], size, backgrounds[phase])
            });
            assert_ne!(
                expected[0], expected[1],
                "radius must change rendered pixels"
            );

            let mut renderer = pollster::block_on(Renderer::new()).unwrap();
            for frame in 0..4 {
                let phase = frame % 2;
                let plan = renderer
                    .plan_scene_frame(&scenes[phase], size, backgrounds[phase], true)
                    .unwrap();
                let commands = renderer.encode_scene_plan(plan).unwrap();
                let pixels = renderer.read_frame(commands, size).unwrap();
                assert!(
                    pixels == expected[frame % 2],
                    "frame {frame}, panes {panes}"
                );
                let stats = renderer.batch_stats();
                let captures = u64::from(panes) * u64::from(frame == 0 || !clean_inputs);
                assert_eq!(stats.backdrop_copies, captures);
                assert_eq!(stats.backdrop_mip_passes, 2 * captures);
            }
        }
    }

    #[plico_test::gpu]
    fn sampled_effect_binding_follows_the_output_texture(mut renderer: Renderer) {
        let mut text = TextContext::new();
        let id = ShaderEffectId::new();
        let source = ShaderEffectSource::new(
            "fn plico_effect(_uv:vec2f)->vec4f {return vec4f(plico.values[0].x,0.,1.,1.);}",
        )
        .unwrap();
        let mut encode = |width, red| {
            let mut paint = plico_renderer::widget::PaintContext::new(width, 16., 1., &mut text);
            paint.draw_shader_effect(id, source.clone(), 0., [red].into());
            let prepared = renderer.prepare_scene(&paint.finish(), [32, 16]).unwrap();
            let items = DrawSource::Prepared(&prepared);
            let crate::Draw::Effect(effect, _) = items.iter().next().unwrap() else {
                panic!("expected a shader surface");
            };
            renderer.prepare_effect_frame(items).unwrap();
            let mut encoder = renderer.device.create_command_encoder(&Default::default());
            let image = renderer.render_effect(effect, &mut encoder).unwrap();
            renderer
                .effects
                .as_mut()
                .unwrap()
                .finish_frame(&renderer.queue);
            renderer.submit_frame_commands(encoder).unwrap();
            image
        };
        let original = encode(16., 0.25);
        let unchanged = encode(16., 0.25);
        let animated = encode(16., 0.5);
        let resized = encode(32., 0.5);
        assert!(std::rc::Rc::ptr_eq(&original, &unchanged));
        assert!(std::rc::Rc::ptr_eq(&original, &animated));
        assert!(!std::rc::Rc::ptr_eq(&original, &resized));
    }

    #[plico_test::gpu]
    fn offscreen_uniform_pages_render_after_an_abandoned_frame() {
        let source = ShaderEffectSource::new(
            "fn plico_effect(_uv:vec2f)->vec4f {return vec4f(plico.values[0].x,0.,0.,1.);}",
        )
        .unwrap();
        let ids: [_; 33] = std::array::from_fn(|_| ShaderEffectId::new());
        let mut text = TextContext::new();
        let scenes = [0, 13].map(|phase| {
            let mut scene = Scene::new();
            for (index, id) in ids.into_iter().enumerate() {
                let mut paint = plico_renderer::widget::PaintContext::new(4., 4., 1., &mut text);
                let red = f32::from(index as u8 * 7 + phase) / 255.;
                paint.draw_shader_effect(id, source.clone(), 0., [red].into());
                scene.append_scene(paint.finish(), Affine::translate((index as f64 * 4., 0.)));
            }
            scene
        });
        let size = [132, 4];
        let mut renderer = pollster::block_on(Renderer::new()).unwrap();
        for (index, scene) in scenes.iter().enumerate() {
            if index != 0 {
                let plan = renderer
                    .plan_scene_frame(scene, size, [0.; 4], false)
                    .unwrap();
                let commands = renderer.encode_scene_plan(plan).unwrap();
                #[cfg(feature = "surface")]
                renderer.abandon_scene_frame(commands);
                #[cfg(not(feature = "surface"))]
                drop(commands);
            }
            let pixels = render_full(&mut renderer, scene, size);
            for pane in 0..33 {
                let offset = pane * 16;
                assert_eq!(
                    &pixels[offset..offset + 4],
                    &[pane as u8 * 7 + index as u8 * 13, 0, 0, 255]
                );
            }
        }
    }

    #[plico_test::gpu]
    fn offscreen_effect_binding_reuse_preserves_animated_uniforms() {
        const SIZE: [u32; 2] = [128, 128];
        let mut text = TextContext::new();
        let source = ShaderEffectSource::new(
            "fn plico_effect(_uv:vec2f)->vec4f {return vec4f(plico.values[0].x,0.,1.,1.);}",
        )
        .unwrap();
        let ids: [_; 64] = std::array::from_fn(|_| ShaderEffectId::new());
        let scenes = [0.25, 0.5].map(|red| {
            let mut scene = Scene::new();
            for (index, id) in ids.into_iter().enumerate() {
                let mut paint = plico_renderer::widget::PaintContext::new(16., 16., 1., &mut text);
                paint.draw_shader_effect(id, source.clone(), 0., [red].into());
                scene.append_scene(
                    paint.finish(),
                    Affine::translate(((index % 8) as f64 * 16., (index / 8) as f64 * 16.)),
                );
            }
            scene
        });
        for animated in [false, true] {
            let mut renderer = pollster::block_on(Renderer::new()).unwrap();
            for frame in 0..4 {
                let index = usize::from(animated) * (frame % 2);
                let plan = renderer
                    .plan_scene_frame(&scenes[index], SIZE, [0.; 4], false)
                    .unwrap();
                let commands = renderer.encode_scene_plan(plan).unwrap();
                let pixels = renderer.read_frame(commands, SIZE).unwrap();
                assert_eq!(&pixels[..4], &[64 + 64 * index as u8, 0, 255, 255]);
                assert_eq!(renderer.effect_cache_stats().0, 64);
            }
        }
    }
}
