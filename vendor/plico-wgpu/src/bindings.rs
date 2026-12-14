//! Helpers for renderer bindings whose shader slots are consecutive.
use wgpu::util::DeviceExt;
use wgpu::{
    BindGroup, BindGroupLayout, BindingResource, BindingType, Buffer, Device, ShaderStages,
    TextureViewDimension,
};

pub const UNIFORM: BindingType = uniform_slot(None);

pub const fn uniform_slot(min_binding_size: Option<wgpu::BufferSize>) -> BindingType {
    BindingType::Buffer {
        ty: wgpu::BufferBindingType::Uniform,
        has_dynamic_offset: false,
        min_binding_size,
    }
}
pub const FILTERING_SAMPLER: BindingType =
    BindingType::Sampler(wgpu::SamplerBindingType::Filtering);

pub const fn sampled(view_dimension: TextureViewDimension, filterable: bool) -> BindingType {
    BindingType::Texture {
        sample_type: wgpu::TextureSampleType::Float { filterable },
        view_dimension,
        multisampled: false,
    }
}

pub fn uniform(device: &Device, label: Option<&str>, initial: &impl bytemuck::Pod) -> Buffer {
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label,
        contents: bytemuck::bytes_of(initial),
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    })
}

/// Bindings appear in WGSL order, with no gaps in their binding numbers.
pub fn layout<const N: usize>(
    device: &Device,
    label: Option<&str>,
    slots: [(ShaderStages, BindingType); N],
) -> BindGroupLayout {
    let mut binding = 0;
    let entries = slots.map(|(visibility, ty)| {
        let entry = wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty,
            count: None,
        };
        binding += 1;
        entry
    });
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label,
        entries: &entries,
    })
}

#[inline]
pub fn group<const N: usize>(
    device: &Device,
    label: Option<&str>,
    layout: &BindGroupLayout,
    resources: [BindingResource<'_>; N],
) -> BindGroup {
    let mut binding = 0;
    let entries = resources.map(|resource| {
        let entry = wgpu::BindGroupEntry { binding, resource };
        binding += 1;
        entry
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label,
        layout,
        entries: &entries,
    })
}
