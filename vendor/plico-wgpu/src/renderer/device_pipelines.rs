use super::*;
use crate::bindings;
use std::{cell::OnceCell, sync::OnceLock};

const QUAD_WGSL: &str = concat!(
    include_str!("../shape_coverage.wgsl"),
    include_str!("../clip_mask.wgsl"),
    include_str!("../quad.wgsl")
);

type ClassPipelines = [OnceLock<wgpu::RenderPipeline>; PipelineClass::COUNT];

#[cfg(not(target_arch = "wasm32"))]
type SharedClassPipelines = std::sync::Arc<ClassPipelines>;
#[cfg(target_arch = "wasm32")]
type SharedClassPipelines = std::rc::Rc<ClassPipelines>;

pub(crate) struct DevicePipelines {
    #[cfg(not(target_arch = "wasm32"))]
    _worker: Option<ClassPipelineWorker>,
    pub(super) frame_layout: wgpu::BindGroupLayout,
    pub(super) atlas_layout: wgpu::BindGroupLayout,
    pub(super) layout: wgpu::PipelineLayout,
    pub(super) clear_pipeline: wgpu::RenderPipeline,
    pub(super) default_module: wgpu::ShaderModule,
    pub(super) default_pipeline: wgpu::RenderPipeline,
    pub(super) image_samplers: std::rc::Rc<crate::image::ImageSamplers>,
    pub(super) blit: crate::blit::BlitPipelines,
    pub(super) plus: OnceCell<wgpu::RenderPipeline>,
    pub(super) erase: OnceCell<wgpu::RenderPipeline>,
    video: OnceCell<VideoPipeline>,
    pub(super) classes: SharedClassPipelines,
}

impl DevicePipelines {
    pub(crate) async fn new(device: &wgpu::Device) -> Result<Self> {
        let frame_layout = bindings::layout(
            device,
            Some("quad frame layout"),
            [(
                wgpu::ShaderStages::VERTEX_FRAGMENT,
                bindings::uniform_slot(wgpu::BufferSize::new(FrameUniform::SIZE)),
            )],
        );
        let clear_shader = crate::pipeline::shader_module(
            device,
            "Plico damaged region replacement",
            include_str!("../clear.wgsl").into(),
        );
        let clear_layout = crate::pipeline::layout(device, None, &[Some(&frame_layout)]);
        let clear_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Plico replace background"),
            layout: Some(&clear_layout),
            vertex: wgpu::VertexState {
                module: &clear_shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Instance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4],
                })],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &clear_shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let atlas_layout = crate::texture::AtlasTexture::binding_layout(device);
        let layout = crate::pipeline::layout(
            device,
            None,
            &[
                Some(&frame_layout),
                Some(&atlas_layout),
                Some(&atlas_layout),
            ],
        );
        let classes = SharedClassPipelines::new(std::array::from_fn(|_| OnceLock::new()));
        #[cfg(not(target_arch = "wasm32"))]
        let worker = Self::warm_in_background(device, &layout, classes.clone());
        #[cfg(target_arch = "wasm32")]
        Self::warm(device, &layout, &classes, || false);
        let (default_module, default_pipeline) =
            Self::compile_material(device, &layout, DEFAULT_MATERIAL).await?;

        Ok(Self {
            #[cfg(not(target_arch = "wasm32"))]
            _worker: worker,
            frame_layout,
            atlas_layout,
            layout,
            clear_pipeline,
            default_module,
            default_pipeline,
            image_samplers: Default::default(),
            blit: Default::default(),
            plus: OnceCell::new(),
            erase: OnceCell::new(),
            video: OnceCell::new(),
            classes,
        })
    }

    pub(super) fn video(&self, device: &wgpu::Device) -> &VideoPipeline {
        self.video.get_or_init(|| {
            let fragment = wgpu::ShaderStages::FRAGMENT;
            let texture = bindings::sampled(wgpu::TextureViewDimension::D2, true);
            let binding_layout = bindings::layout(
                device,
                Some("Plico NV12 video"),
                [
                    (fragment, texture),
                    (fragment, bindings::FILTERING_SAMPLER),
                    (fragment, texture),
                ],
            );
            let layout = crate::pipeline::layout(
                device,
                Some("Plico NV12 video pipeline layout"),
                &[
                    Some(&self.frame_layout),
                    Some(&binding_layout),
                    Some(&self.atlas_layout),
                ],
            );
            let source = QUAD_WGSL.rsplit_once("@fragment").expect("quad fragment").0;
            let code = format!(
                "{source}\n{}\n{}",
                include_str!("../video_yuv.wgsl"),
                include_str!("../video_quad.wgsl"),
            );
            let pipeline = Self::compile_class(
                device,
                &layout,
                &code,
                "",
                ("vs_main", "fs_video"),
                "Plico NV12 video",
            );
            VideoPipeline {
                binding_layout,
                pipeline,
            }
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn warm_in_background(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        classes: SharedClassPipelines,
    ) -> Option<ClassPipelineWorker> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancelled.clone();
        let warm_device = device.clone();
        let warm_layout = layout.clone();
        let warm_classes = classes.clone();
        match std::thread::Builder::new()
            .name("plico-class-pipelines".into())
            .spawn(move || {
                Self::warm(&warm_device, &warm_layout, &warm_classes, || {
                    cancel_worker.load(Ordering::Relaxed)
                });
            }) {
            Ok(thread) => Some(ClassPipelineWorker {
                cancelled,
                thread: Some(thread),
            }),
            Err(_) => {
                Self::warm(device, layout, &classes, || false);
                None
            }
        }
    }

    fn warm(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        classes: &ClassPipelines,
        cancelled: impl Fn() -> bool,
    ) {
        let source = QUAD_WGSL;
        let common = &source[..source
            .rfind("@fragment")
            .expect("the quad shader defines one fragment entry point")];
        for (class, fragment, entry_points, label) in Self::class_pipeline_specs() {
            if cancelled() {
                break;
            }
            let slot = class.slot().expect("class pipeline must be specialized");
            classes[slot].get_or_init(|| {
                Self::compile_class(device, layout, common, fragment, entry_points, label)
            });
        }
    }

    pub(super) async fn compile_material(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        material: &str,
    ) -> Result<(wgpu::ShaderModule, wgpu::RenderPipeline)> {
        if material.len() > 64 * 1024 {
            return Err(Error::Shader {
                message: "material exceeds 64 KiB".into(),
            });
        }
        let source = QUAD_WGSL
            .replace("// PLICO_INTERFACE", crate::MATERIAL_INTERFACE)
            .replace("// PLICO_MATERIAL", material);
        let module = naga::front::wgsl::parse_str(&source).map_err(|e| Error::Shader {
            message: e.emit_to_string(&source),
        })?;
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::default(),
        )
        .validate(&module)
        .map_err(|e| Error::Shader {
            message: e.to_string(),
        })?;
        if module
            .global_variables
            .iter()
            .filter(|(_, g)| g.binding.is_some())
            .count()
            != 5
            || module.entry_points.len() != 2
        {
            return Err(Error::Shader {
                message: "materials cannot introduce bindings or entry points".into(),
            });
        }
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = crate::pipeline::shader_module(device, "Plico quad material", source.into());
        let pipeline = Self::quad_pipeline(
            device,
            layout,
            &shader,
            ("vs_main", "fs_main"),
            &wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            "Plico SDF quads",
        );
        if let Some(error) = scope.pop().await {
            return Err(Error::Shader {
                message: error.to_string(),
            });
        }
        Ok((shader, pipeline))
    }

    pub(super) fn quad_pipeline(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        shader: &wgpu::ShaderModule,
        entry_points: (&str, &str),
        blend: &wgpu::BlendState,
        label: &str,
    ) -> wgpu::RenderPipeline {
        let attributes = wgpu::vertex_attr_array![0=>Float32x4,1=>Float32x4,2=>Float32x4,3=>Float32x4,4=>Float32x4,5=>Float32x4,6=>Float32x4,7=>Float32x4,8=>Float32x4,9=>Float32x4,10=>Float32x4];
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some(entry_points.0),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Instance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &attributes,
                })],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some(entry_points.1),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(*blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        })
    }
    fn compile_class(
        device: &wgpu::Device,
        layout: &wgpu::PipelineLayout,
        common: &str,
        class: &str,
        entry_points: (&str, &str),
        label: &str,
    ) -> wgpu::RenderPipeline {
        let shader =
            crate::pipeline::shader_module(device, label, format!("{common}\n{class}").into());
        Self::quad_pipeline(
            device,
            layout,
            &shader,
            entry_points,
            &wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            label,
        )
    }
    fn class_pipeline_specs() -> [ClassPipelineSpec; PipelineClass::COUNT] {
        [
            (
                PipelineClass::Plain,
                PLAIN_CLASS_SHADER,
                ("vs_plain", "fs_main"),
                "Plico plain quads",
            ),
            (
                PipelineClass::Glyph,
                GLYPH_CLASS_SHADER,
                ("vs_glyph", "fs_main"),
                "Plico glyph quads",
            ),
            (
                PipelineClass::Image,
                IMAGE_CLASS_SHADER,
                ("vs_image", "fs_main"),
                "Plico image quads",
            ),
            (
                PipelineClass::Fill,
                FILL_CLASS_SHADER,
                ("vs_fill", "fs_main"),
                "Plico fill quads",
            ),
            (
                PipelineClass::Shadow,
                SHADOW_CLASS_SHADER,
                ("vs_shadow", "fs_main"),
                "Plico shadow quads",
            ),
            (
                PipelineClass::Contour,
                SHADOW_CLASS_SHADER,
                ("vs_shadow", "fs_contour"),
                "Plico continuous contour fills",
            ),
            (
                PipelineClass::ColorGlyph,
                COLOR_GLYPH_CLASS_SHADER,
                ("vs_color_glyph", "fs_main"),
                "Plico color glyph quads",
            ),
            (
                PipelineClass::PlainGlyph,
                PLAIN_GLYPH_SHADER,
                ("vs_main", "fs_plain_glyph"),
                "Plico plain and glyph quads",
            ),
            (
                PipelineClass::PathGradient,
                IMAGE_CLASS_SHADER,
                ("vs_image", "fs_path_gradient"),
                "Plico gradient path masks",
            ),
        ]
    }
}

pub(super) struct VideoPipeline {
    pub(super) binding_layout: wgpu::BindGroupLayout,
    pub(super) pipeline: wgpu::RenderPipeline,
}
