use super::*;

// Priming is a latency optimization. A cold software adapter can exceed the
// wait budget, but the subsequent copy stays ordered on the same queue.
#[cfg(feature = "surface")]
fn startup_poll(result: std::result::Result<wgpu::PollStatus, wgpu::PollError>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(wgpu::PollError::Timeout) => {
            tracing::debug!("startup frame still queued at exposure");
            Ok(())
        }
        Err(source) => Err(Error::Poll { source }),
    }
}

#[cfg(feature = "surface")]
#[test]
fn startup_poll_tolerates_only_timeout() {
    assert!(startup_poll(Err(wgpu::PollError::Timeout)).is_ok());
    assert!(matches!(
        startup_poll(Err(wgpu::PollError::WrongSubmissionIndex(2, 1))),
        Err(Error::Poll { .. })
    ));
}

impl Renderer {
    pub fn surface_capabilities(&self, surface: &wgpu::Surface<'_>) -> wgpu::SurfaceCapabilities {
        surface.get_capabilities(&self.adapter)
    }
    pub fn configure_surface(
        &self,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) {
        surface.configure(&self.device, config);
    }
    #[cfg(feature = "surface")]
    pub(crate) fn configure_recovered_surface(
        &self,
        surface: &wgpu::Surface<'_>,
        config: &wgpu::SurfaceConfiguration,
    ) -> Result<()> {
        let validation = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let internal = self.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let memory = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        self.configure_surface(surface, config);
        let memory = pollster::block_on(memory.pop());
        let internal = pollster::block_on(internal.pop());
        let validation = pollster::block_on(validation.pop());
        if let Some(error) = memory.or(internal).or(validation) {
            return Err(Error::Surface {
                message: error.to_string(),
            });
        }
        Ok(())
    }

    /// GPU-only submit to a window/offscreen view, without readback or CPU waiting.
    /// Destination must have the requested size and format and support RENDER_ATTACHMENT.
    #[tracing::instrument(name="plico_wgpu.render_to_view",skip_all,fields(width=size[0],height=size[1]))]
    pub fn render_to_view(
        &mut self,
        items: &[crate::Draw<'_>],
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
        destination: &wgpu::TextureView,
        format: wgpu::TextureFormat,
    ) -> Result<()> {
        if !matches!(
            format,
            wgpu::TextureFormat::Rgba8Unorm
                | wgpu::TextureFormat::Rgba8UnormSrgb
                | wgpu::TextureFormat::Bgra8Unorm
                | wgpu::TextureFormat::Bgra8UnormSrgb
        ) {
            return Err(Error::InvalidInput {
                reason: "unsupported present target format".into(),
            });
        }
        let encoder = self.encode_frame(items, size, background, time)?;
        self.submit_to_view(encoder, destination, format)
    }
    /// One startup frame, with no drawable held and no readback texture/buffer.
    /// Allow a bounded wait before exposure; regular frames never use this wait.
    #[cfg(feature = "surface")]
    #[tracing::instrument(name = "wgpu.startup_prime", skip_all)]
    pub(crate) fn prime_scene_plan(
        &mut self,
        plan: crate::scene::SceneFramePlan,
    ) -> Result<wgpu::CommandEncoder> {
        let result = (|| {
            let encoder = self.encode_scene_plan(plan)?;
            let submission = self.submit_present_commands(encoder, Instant::now())?;
            let wait_started = Instant::now();
            startup_poll(self.device.poll(wgpu::PollType::Wait {
                submission_index: submission,
                timeout: Some(std::time::Duration::from_secs(1)),
            }))?;
            self.frame_budget.wait_ms += wait_started.elapsed().as_secs_f64() * 1e3;
            self.poll_gpu_budget();
            Ok(self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("initial window copy"),
                }))
        })();
        if result.is_err() {
            self.invalidate_scene_damage();
        }
        result
    }

    /// Drop unsubmitted draw commands after failed acquisition, while flushing
    /// pending write_buffer/write_texture staging. Otherwise repeated failures
    /// can retain upload staging until some future successful submission.
    #[cfg(feature = "surface")]
    pub(crate) fn abandon_scene_frame(&mut self, encoder: wgpu::CommandEncoder) {
        self.cancel_gpu_budget();
        self.frame_prefix_commands.clear();
        self.backdrop_pool.discard_frame();
        if let Some(effects) = &mut self.effects {
            effects.discard_pending_outputs();
        }
        drop(encoder);
        self.queue.submit([]);
        self.invalidate_scene_damage();
    }
    pub(crate) fn prepare_present(&mut self, format: wgpu::TextureFormat) -> Result<()> {
        if self.blitter.as_ref().is_none_or(|b| b.format != format) {
            let blitter = self
                .pipelines
                .blit
                .blitter(&self.device, format)
                .ok_or_else(|| Error::InvalidInput {
                    reason: "unsupported present target format".into(),
                })?;
            self.blitter = Some(blitter);
        }
        Ok(())
    }
    #[tracing::instrument(
        level = "debug",
        target = "plico::perf",
        name = "wgpu.submit",
        skip_all
    )]
    pub(crate) fn submit_to_view(
        &mut self,
        mut encoder: wgpu::CommandEncoder,
        destination: &wgpu::TextureView,
        format: wgpu::TextureFormat,
    ) -> Result<()> {
        self.prepare_present(format)?;
        let submit_started = Instant::now();
        let view = &self.target.as_ref().unwrap().view;
        self.blitter
            .as_mut()
            .unwrap()
            .encode(&self.device, &mut encoder, view, destination);
        self.submit_present_commands(encoder, submit_started)
            .map(drop)
    }

    #[cfg(any(feature = "surface", test))]
    #[tracing::instrument(
        level = "debug",
        target = "plico::perf",
        name = "wgpu.submit",
        fields(method = "texture_copy"),
        skip_all
    )]
    pub(crate) fn submit_present_copy(
        &mut self,
        mut encoder: wgpu::CommandEncoder,
        destination: &wgpu::Texture,
    ) -> Result<()> {
        let submit_started = Instant::now();
        self.encode_present_copy(&mut encoder, destination);
        self.submit_present_commands(encoder, submit_started)
            .map(drop)
    }

    #[cfg(any(feature = "surface", test))]
    pub(crate) fn encode_present_copy(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        destination: &wgpu::Texture,
    ) {
        let source = &self.target.as_ref().unwrap().texture;
        debug_assert_eq!(source.format(), destination.format());
        debug_assert!(
            source.width() <= destination.width() && source.height() <= destination.height()
        );
        encoder.copy_texture_to_texture(
            source.as_image_copy(),
            destination.as_image_copy(),
            source.size(),
        );
    }

    pub(crate) fn submit_present_commands(
        &mut self,
        encoder: wgpu::CommandEncoder,
        started: Instant,
    ) -> Result<Option<wgpu::SubmissionIndex>> {
        let submission = self.submit_frame_commands(encoder)?;
        self.frame_budget.submit_ms += started.elapsed().as_secs_f64() * 1e3;
        Ok(submission)
    }
}

impl Renderer {
    // GPU redraw heuristics can choose a full pass even when the logical
    // change is partial. Both presentation paths advertise the latter.
    #[cfg(all(feature = "surface", target_os = "linux", not(plico_wgpu_30)))]
    pub(crate) fn presentation_damage<'a>(
        &self,
        hints: &'a mut [wgpu::Rect<u32>],
    ) -> &'a [wgpu::Rect<u32>] {
        present_damage(self.scene_damage.damage_rects(), hints)
    }

    /// Only window scene submissions have a matching damage baseline. Keep
    /// filling the entire swapchain image even when the compositor can skip
    /// most of it. An empty hint means full presentation.
    #[cfg(feature = "surface")]
    pub(crate) fn present_scene(&self, frame: wgpu::SurfaceTexture) {
        #[cfg(all(target_os = "linux", not(plico_wgpu_30)))]
        if self.info.backend == wgpu::Backend::Vulkan {
            let mut hints = [wgpu::Rect::default(); 8];
            let rects = self.presentation_damage(&mut hints);
            if !rects.is_empty() {
                self.queue.present_with_damage(frame, rects);
                return;
            }
        }
        self.present(frame);
    }

    /// Present a frame submitted on this renderer's queue.
    pub fn present(&self, frame: wgpu::SurfaceTexture) {
        self.queue.present(frame);
    }
}

#[cfg(all(feature = "surface", target_os = "linux", not(plico_wgpu_30)))]
fn present_damage<'a>(
    damage: &plico_renderer::damage::DamageRects,
    scratch: &'a mut [wgpu::Rect<u32>],
) -> &'a [wgpu::Rect<u32>] {
    if damage.is_full() {
        return &[];
    }
    // Never truncate a list of disjoint dirty regions.
    let Some(hints) = scratch.get_mut(..damage.rects().len()) else {
        return &[];
    };
    for (hint, r) in hints.iter_mut().zip(damage.rects()) {
        *hint = wgpu::Rect {
            x: r.x0 as u32,
            y: r.y0 as u32,
            w: r.width() as u32,
            h: r.height() as u32,
        };
    }
    hints
}

#[cfg(all(test, feature = "surface", target_os = "linux", not(plico_wgpu_30)))]
#[test]
fn present_hints_cover_old_and_new_pixels_or_fall_back_to_full() {
    let mut tracker = plico_renderer::damage::SceneDamageTracker::default();
    tracker.set_multi_rect_damage(true);
    let mut hints = [wgpu::Rect::default(); 8];
    for (x, initial) in [(0., true), (81., false)] {
        let mut scene = plico_renderer::Scene::new();
        let rect = kurbo::Rect::new(x, 12.5, x + 10., 18.5);
        scene.fill_shape(peniko::Color::BLACK, &rect);
        tracker.update(&scene, 100, 40, |_| Some(rect));
        let damage = tracker.damage_rects();
        if initial {
            assert!(present_damage(damage, &mut hints).is_empty());
        } else {
            // Both the ink and clip guards contribute one pixel, then the
            // tracker rounds outward and clips the old footprint at x = 0.
            let mut rects: Vec<_> = present_damage(damage, &mut hints)
                .iter()
                .map(|r| [r.x, r.y, r.w, r.h])
                .collect();
            rects.sort_unstable();
            assert_eq!(rects, [[0, 10, 12, 11], [79, 10, 14, 11]]);
            assert!(present_damage(damage, &mut hints[..1]).is_empty());
        }
    }
    tracker.invalidate();
    assert!(present_damage(tracker.damage_rects(), &mut hints).is_empty());
}
