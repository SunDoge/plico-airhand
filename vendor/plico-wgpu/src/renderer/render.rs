use super::*;

impl Renderer {
    #[cfg(all(feature = "recording", not(target_arch = "wasm32")))]
    pub(crate) fn copy_retained_frame(
        &self,
        reuse: Option<crate::RetainedFrameReadback>,
    ) -> Option<crate::RetainedFrameReadback> {
        let target = self.target.as_ref()?;
        crate::RetainedFrameReadback::copy(
            &self.device,
            &self.queue,
            &target.texture,
            target.size,
            target.pitch,
            reuse,
        )
    }

    /// Offscreen readback; window submission uses render_to_view instead.
    pub fn render_items(
        &mut self,
        items: &[crate::Draw<'_>],
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
    ) -> Result<Vec<u8>> {
        let encoder = self.encode_frame(items, size, background, time)?;
        self.read_frame(encoder, size)
    }
    /// Full offscreen replay of an immutable prepared scene without collecting
    /// an intermediate vector of borrowed draw commands.
    pub fn render_prepared(
        &mut self,
        prepared: &crate::scene::PreparedScene,
        size: [u32; 2],
        background: [f32; 4],
        time: f32,
    ) -> Result<Vec<u8>> {
        self.scene_damage.invalidate();
        let encoder = self.encode_frame_regions(
            DrawSource::Prepared(prepared),
            size,
            background,
            time,
            None,
        )?;
        self.read_frame(encoder, size)
    }
    /// Read the retained premultiplied RGBA8 target without repainting or changing
    /// damage history. None means no target (including after trim). This explicit
    /// GPU readback waits for submitted work; it is not a WindowServer screenshot.
    pub fn read_retained_rgba(&mut self) -> Result<Option<([u32; 2], Vec<u8>)>> {
        let Some(size) = self.target.as_ref().map(|target| target.size) else {
            return Ok(None);
        };
        let encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Plico retained frame snapshot"),
            });
        let pixels = self.read_pixels(encoder, size, false)?;
        Ok(Some((size, pixels)))
    }
    pub(crate) fn read_frame(
        &mut self,
        encoder: wgpu::CommandEncoder,
        size: [u32; 2],
    ) -> Result<Vec<u8>> {
        self.read_pixels(encoder, size, true)
    }

    #[tracing::instrument(
        level = "debug",
        target = "plico::perf",
        name = "wgpu.readback_including_gpu_wait",
        skip_all
    )]
    fn read_pixels(
        &mut self,
        mut encoder: wgpu::CommandEncoder,
        size: [u32; 2],
        includes_frame: bool,
    ) -> Result<Vec<u8>> {
        let (texture, layout, readback) = {
            let target = self.target.as_mut().expect("encode_frame created target");
            let layout = crate::readback::Layout {
                size,
                pitch: target.pitch,
            };
            let readback = target
                .readback
                .get_or_insert_with(|| layout.allocate(&self.device, "Plico readback"));
            (target.texture.clone(), layout, readback.clone())
        };
        // Capture adds a full-frame transfer after rendering. Keep it outside
        // the frame budget so this sample can be compared with window rendering.
        let timing_slot = if includes_frame {
            self.end_gpu_budget(&mut encoder)
        } else {
            None
        };
        layout.copy(&mut encoder, &texture, &readback);
        let submit_started = Instant::now();
        let submission = if includes_frame {
            let submission = self.submit_timed_frame_commands(encoder, timing_slot)?;
            self.frame_budget.submit_ms += submit_started.elapsed().as_secs_f64() * 1e3;
            submission
        } else {
            // A retained snapshot must not submit or commit a deferred window frame.
            let submission = self.queue.submit([encoder.finish()]);
            #[cfg(plico_wgpu_30)]
            let submission = Some(submission);
            submission
        }
        .ok_or(Error::Submission)?;
        let mapped = layout.map(&readback);
        let wait_started = Instant::now();
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
            .context(crate::PollSnafu)?;
        if includes_frame {
            self.frame_budget.wait_ms += wait_started.elapsed().as_secs_f64() * 1e3;
            self.poll_gpu_budget();
        }
        mapped
            .recv()
            .map_err(crate::readback::failed)?
            .map_err(crate::readback::failed)?;
        layout.pixels(&readback)
    }
}
