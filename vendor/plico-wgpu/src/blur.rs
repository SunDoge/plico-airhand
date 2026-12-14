//! Separable premultiplied Gaussian image filtering, entirely on the GPU.

use crate::bindings;
/// The compute pipeline, or the render-pass pipeline on backends without
/// compute support (WebGL2): the same convolution drawn by a fullscreen
/// triangle into a render attachment.
enum Pass {
    Compute(wgpu::ComputePipeline),
    Render(wgpu::RenderPipeline),
}
pub(crate) struct Blur {
    pass: Pass,
}
pub(crate) struct Workspace {
    temporary: wgpu::Texture,
    pub output: wgpu::Texture,
    uniforms: [wgpu::Buffer; 2],
    parameters: Option<[u32; 7]>,
    binds: [wgpu::BindGroup; 2],
    /// Destination views per axis; render passes need them as attachments,
    /// compute passes already address them through the bind group.
    destinations: [wgpu::TextureView; 2],
    pub timing: Option<Timing>,
}
pub(crate) struct ComputeJob {
    binds: [wgpu::BindGroup; 2],
    columns: u32,
    rows: [u32; 2],
    timestamp: Option<(wgpu::QuerySet, u32)>,
}
pub(crate) struct Timing {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    pub readback: wgpu::Buffer,
}
impl Workspace {
    pub fn output_view(&self) -> &wgpu::TextureView {
        &self.destinations[1]
    }

    fn update_parameters(
        &mut self,
        queue: &wgpu::Queue,
        sigma: f32,
        edge: plico_renderer::filter::BlurEdge,
        radius: u32,
        source_ink: Option<[u32; 4]>,
    ) {
        let [left, top, right, bottom] = source_ink.unwrap_or([0; 4]);
        let parameters = [
            sigma.to_bits(),
            edge as u32,
            radius,
            left,
            top,
            right,
            bottom,
        ];
        if self.parameters != Some(parameters) {
            let weight = source_ink.map_or(0., |_| {
                let radius = (4. * sigma).ceil() as i32;
                let falloff = -0.5 / (sigma * sigma);
                (-radius..=radius)
                    .map(|tap| (falloff * (tap * tap) as f32).exp())
                    .sum::<f32>()
            });
            let [sigma, edge, radius, ..] = parameters;
            for (axis, buffer) in self.uniforms.iter().enumerate() {
                queue.write_buffer(
                    buffer,
                    0,
                    bytemuck::cast_slice(&[
                        sigma,
                        axis as u32,
                        edge,
                        radius,
                        left,
                        top,
                        right,
                        bottom,
                        weight.to_bits(),
                        0,
                        0,
                        0,
                    ]),
                );
            }
            self.parameters = Some(parameters);
        }
    }
}
impl Blur {
    pub fn new(device: &wgpu::Device) -> Self {
        Self::with_constants(device, &[])
    }
    pub fn for_backdrop(device: &wgpu::Device) -> Self {
        Self::with_constants(device, &[("FIXED_CLAMP", 1.)])
    }
    fn with_constants(device: &wgpu::Device, constants: &[(&str, f64)]) -> Self {
        let module = crate::pipeline::shader_module(
            device,
            "Plico Gaussian blur",
            concat!(include_str!("blur.wgsl"), include_str!("blur_edge.wgsl")).into(),
        );
        let pass = if crate::mipmap::MipGenerator::supported(device) {
            Pass::Compute(crate::pipeline::compute(
                device,
                "Plico separable blur",
                &module,
                constants,
            ))
        } else {
            let render = crate::pipeline::shader_module(
                device,
                "Plico Gaussian blur pass",
                concat!(
                    include_str!("fullscreen_vertex.wgsl"),
                    include_str!("blur_pass.wgsl"),
                    include_str!("blur_edge.wgsl")
                )
                .into(),
            );
            let layout = bindings::layout(
                device,
                Some("Plico blur pass layout"),
                [
                    (
                        wgpu::ShaderStages::FRAGMENT,
                        bindings::sampled(wgpu::TextureViewDimension::D2, false),
                    ),
                    (
                        wgpu::ShaderStages::FRAGMENT,
                        bindings::uniform_slot(wgpu::BufferSize::new(16)),
                    ),
                ],
            );
            let layout =
                crate::pipeline::layout(device, Some("Plico blur pass pipeline"), &[Some(&layout)]);
            Pass::Render(crate::pipeline::fullscreen_color(
                device,
                "Plico Gaussian blur pass",
                &layout,
                &render,
                (wgpu::TextureFormat::Rgba8Unorm, None),
                ("vs", "fs"),
                &[],
            ))
        };
        Self { pass }
    }
    pub fn workspace(
        &self,
        device: &wgpu::Device,
        source: &wgpu::Texture,
        size: [u32; 2],
    ) -> Workspace {
        self.workspace_with_output(device, source, size, None, None)
    }

    pub fn backdrop_workspace(
        &self,
        device: &wgpu::Device,
        source: &wgpu::Texture,
        size: [u32; 2],
        temporary: &wgpu::Texture,
    ) -> Workspace {
        self.workspace_with_output(device, source, size, Some(temporary), None)
    }

    pub fn foreground_workspace(
        &self,
        device: &wgpu::Device,
        source: &wgpu::Texture,
        size: [u32; 2],
    ) -> Workspace {
        // The layer's unfiltered raster has no readers after the first axis.
        // Keep one temporary per layer, then write the second axis back.
        self.workspace_with_output(device, source, size, None, Some(source))
    }

    pub(crate) fn allocate_intermediate(
        &self,
        device: &wgpu::Device,
        [width, height]: [u32; 2],
    ) -> wgpu::Texture {
        let storage = matches!(self.pass, Pass::Compute(_));
        let usage = wgpu::TextureUsages::TEXTURE_BINDING
            | if storage {
                wgpu::TextureUsages::STORAGE_BINDING
            } else {
                wgpu::TextureUsages::RENDER_ATTACHMENT
            };
        crate::texture::create_2d(
            device,
            Some("Plico pooled blur intermediate"),
            crate::texture::extent_2d([width, height]),
            1,
            wgpu::TextureFormat::Rgba8Unorm,
            usage,
        )
    }

    fn workspace_with_output(
        &self,
        device: &wgpu::Device,
        source: &wgpu::Texture,
        size: [u32; 2],
        temporary: Option<&wgpu::Texture>,
        output: Option<&wgpu::Texture>,
    ) -> Workspace {
        let temporary = temporary
            .cloned()
            .unwrap_or_else(|| self.allocate_intermediate(device, size));
        let output = output
            .cloned()
            .unwrap_or_else(|| self.allocate_intermediate(device, size));
        let uniforms = std::array::from_fn(|_| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("Plico pooled blur parameters"),
                size: 48,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        let destinations = [
            temporary.create_view(&Default::default()),
            output.create_view(&Default::default()),
        ];
        let source_view = source.create_view(&Default::default());
        let binds = std::array::from_fn(|axis| {
            let input = if axis == 0 {
                &source_view
            } else {
                &destinations[0]
            };
            let destination = &destinations[axis];
            match &self.pass {
                Pass::Compute(pipeline) => bindings::group(
                    device,
                    Some("Plico pooled blur axis"),
                    &pipeline.get_bind_group_layout(0),
                    [
                        wgpu::BindingResource::TextureView(input),
                        wgpu::BindingResource::TextureView(destination),
                        uniforms[axis].as_entire_binding(),
                    ],
                ),
                Pass::Render(pipeline) => bindings::group(
                    device,
                    Some("Plico pooled blur axis"),
                    &pipeline.get_bind_group_layout(0),
                    [
                        wgpu::BindingResource::TextureView(input),
                        uniforms[axis].as_entire_binding(),
                    ],
                ),
            }
        });
        // Only the isolated-filter unit profiler reads these query buffers.
        // The app frame timer already brackets both passes with its frame
        // query; resolving four extra timestamps per blur would skew it.
        let timing = (cfg!(test) && device.features().contains(wgpu::Features::TIMESTAMP_QUERY))
            .then(|| Timing {
                queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("Plico blur timestamps"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 4,
                }),
                resolve: device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: 32,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                readback: device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: 32,
                    usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }),
            });
        Workspace {
            temporary,
            output,
            uniforms,
            parameters: None,
            binds,
            destinations,
            timing,
        }
    }
    pub fn dispatch_backdrop_axes(
        &self,
        queue: &wgpu::Queue,
        pass: &mut wgpu::ComputePass<'_>,
        workspace: &mut Workspace,
        sigma: f32,
        radius: u32,
    ) {
        let Pass::Compute(pipeline) = &self.pass else {
            unreachable!("fixed backdrops require compute");
        };
        workspace.update_parameters(
            queue,
            sigma,
            plico_renderer::filter::BlurEdge::Clamp,
            radius,
            None,
        );
        Self::dispatch_axes(pipeline, pass, workspace, workspace.temporary.height());
    }

    fn dispatch_axes(
        pipeline: &wgpu::ComputePipeline,
        pass: &mut wgpu::ComputePass<'_>,
        workspace: &Workspace,
        horizontal_rows: u32,
    ) {
        let size = workspace.temporary.size();
        pass.set_pipeline(pipeline);
        for (bind, rows) in workspace.binds.iter().zip([horizontal_rows, size.height]) {
            pass.set_bind_group(0, bind, &[]);
            pass.dispatch_workgroups(size.width.div_ceil(8), rows.div_ceil(8), 1);
        }
    }

    pub fn supports_pass_timing(&self) -> bool {
        matches!(&self.pass, Pass::Compute(_))
    }

    fn prepare_axes(
        &self,
        queue: &wgpu::Queue,
        workspace: &mut Workspace,
        filter: plico_renderer::filter::GaussianBlur,
        source_ink: Option<[u32; 4]>,
    ) -> (u32, u64) {
        let size = workspace.temporary.size();
        let source_ink = source_ink.filter(|&[left, top, right, bottom]| {
            self.supports_pass_timing()
                && filter.edge == plico_renderer::filter::BlurEdge::Transparent
                && left < right
                && right <= size.width
                && top < bottom
                && bottom <= size.height
                && bottom - top < size.height
        });
        let horizontal_rows = source_ink.map_or(size.height, |[_, top, _, bottom]| bottom - top);
        let pixels = u64::from(size.width) * (u64::from(horizontal_rows) + u64::from(size.height));
        workspace.update_parameters(queue, filter.sigma, filter.edge, 0, source_ink);
        (horizontal_rows, pixels)
    }

    pub fn queue_compute_job(
        &self,
        queue: &wgpu::Queue,
        workspace: &mut Workspace,
        filter: plico_renderer::filter::GaussianBlur,
        source_ink: Option<[u32; 4]>,
        jobs: &mut Vec<ComputeJob>,
        timestamp: Option<(wgpu::QuerySet, u32)>,
    ) -> u64 {
        let (horizontal_rows, pixels) = self.prepare_axes(queue, workspace, filter, source_ink);
        let size = workspace.temporary.size();
        jobs.push(ComputeJob {
            binds: workspace.binds.clone(),
            columns: size.width.div_ceil(8),
            rows: [horizontal_rows.div_ceil(8), size.height.div_ceil(8)],
            timestamp,
        });
        pixels
    }

    pub fn encode_many(&self, encoder: &mut wgpu::CommandEncoder, jobs: &[ComputeJob]) {
        let Pass::Compute(pipeline) = &self.pass else {
            unreachable!("queued foreground convolution requires compute");
        };
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("Plico batched foreground Gaussian"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        for job in jobs {
            if let Some((set, start)) = &job.timestamp {
                pass.write_timestamp(set, *start);
            }
            for (bind, rows) in job.binds.iter().zip(job.rows) {
                pass.set_bind_group(0, bind, &[]);
                pass.dispatch_workgroups(job.columns, rows, 1);
            }
            if let Some((set, start)) = &job.timestamp {
                pass.write_timestamp(set, *start + 1);
            }
        }
    }

    pub fn encode(
        &self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        workspace: &mut Workspace,
        filter: plico_renderer::filter::GaussianBlur,
        source_ink: Option<[u32; 4]>,
        timestamps: Option<wgpu::ComputePassTimestampWrites<'_>>,
    ) -> u64 {
        let size = workspace.temporary.size();
        let (horizontal_rows, pixels) = self.prepare_axes(queue, workspace, filter, source_ink);
        // wgpu tracks texture usages for each dispatch, so the vertical
        // axis can sample the horizontal result in the same compute pass.
        if self.supports_pass_timing()
            && (timestamps.is_some() || workspace.timing.is_none())
            && let Pass::Compute(pipeline) = &self.pass
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("Plico Gaussian blur"),
                timestamp_writes: timestamps,
            });
            Self::dispatch_axes(pipeline, &mut pass, workspace, horizontal_rows);
            return pixels;
        }
        for axis in 0..2 {
            match &self.pass {
                Pass::Compute(pipeline) => {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("Plico Gaussian axis"),
                        timestamp_writes: workspace.timing.as_ref().map(|t| {
                            wgpu::ComputePassTimestampWrites {
                                query_set: &t.queries,
                                beginning_of_pass_write_index: Some(axis as u32 * 2),
                                end_of_pass_write_index: Some(axis as u32 * 2 + 1),
                            }
                        }),
                    });
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &workspace.binds[axis], &[]);
                    let rows = if axis == 0 {
                        horizontal_rows
                    } else {
                        size.height
                    };
                    pass.dispatch_workgroups(size.width.div_ceil(8), rows.div_ceil(8), 1);
                }
                Pass::Render(pipeline) => {
                    let mut pass = crate::pass::color(
                        encoder,
                        Some("Plico Gaussian axis"),
                        &workspace.destinations[axis],
                        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    );
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &workspace.binds[axis], &[]);
                    pass.draw(0..3, 0..1);
                }
            }
        }
        if let Some(timing) = &workspace.timing {
            encoder.resolve_query_set(&timing.queries, 0..4, &timing.resolve, 0);
            encoder.copy_buffer_to_buffer(&timing.resolve, 0, &timing.readback, 0, 32);
        }
        pixels
    }
}
