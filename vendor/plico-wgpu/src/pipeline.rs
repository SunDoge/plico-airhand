pub const FULLSCREEN_VERTEX_WGSL: &str = include_str!("fullscreen_vertex.wgsl");

pub(crate) fn shader_module(
    device: &wgpu::Device,
    label: &str,
    source: std::borrow::Cow<'_, str>,
) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source),
    })
}

/// Bind group slots in shader order, with no immediate data.
pub(crate) fn layout(
    device: &wgpu::Device,
    label: Option<&str>,
    layouts: &[Option<&wgpu::BindGroupLayout>],
) -> wgpu::PipelineLayout {
    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label,
        bind_group_layouts: layouts,
        immediate_size: 0,
    })
}

/// Compute kernel with a WGSL `main` entry and bindings inferred from the shader.
pub(crate) fn compute(
    device: &wgpu::Device,
    label: &str,
    module: &wgpu::ShaderModule,
    constants: &[(&str, f64)],
) -> wgpu::ComputePipeline {
    #[cfg(all(feature = "profiling", feature = "surface"))]
    let _timer = crate::window_profile::PipelineTimer::start();
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: None,
        module,
        entry_point: Some("main"),
        compilation_options: wgpu::PipelineCompilationOptions {
            constants,
            ..Default::default()
        },
        cache: None,
    })
}

/// Single-target pass with a vertex-buffer-free fullscreen triangle.
pub fn fullscreen_color(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    target: (wgpu::TextureFormat, Option<wgpu::BlendState>),
    entry_points: (&str, &str),
    constants: &[(&str, f64)],
) -> wgpu::RenderPipeline {
    #[cfg(all(feature = "profiling", feature = "surface"))]
    let _timer = crate::window_profile::PipelineTimer::start();
    color_pipeline(
        device,
        label,
        layout,
        shader,
        target,
        entry_points,
        constants,
        &[],
    )
}

/// Single color attachment shared by fullscreen and instanced passes.
/// Callers own profiling scopes so pipeline warm-up retains its timing boundaries.
#[allow(clippy::too_many_arguments)]
pub(crate) fn color_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    (format, blend): (wgpu::TextureFormat, Option<wgpu::BlendState>),
    (vertex, fragment): (&str, &str),
    constants: &[(&str, f64)],
    buffers: &[Option<wgpu::VertexBufferLayout<'_>>],
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(vertex),
            compilation_options: Default::default(),
            buffers,
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fragment),
            compilation_options: wgpu::PipelineCompilationOptions {
                constants,
                ..Default::default()
            },
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}
