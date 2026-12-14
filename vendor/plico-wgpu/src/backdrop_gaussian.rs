//! MyGO-style fixed backdrop Gaussian: area reduction, then two separable axes.
use crate::backdrop_batch::MAX_GROUP_MEMBERS;
use crate::bindings;
use crate::blur::{Blur, Workspace};
use rustc_hash::FxHashMap;
use std::rc::{Rc, Weak};

#[derive(Clone, Copy, PartialEq)]
struct SnapshotKey {
    effect: plico_renderer::ShaderEffectId,
    command: usize,
    region: [u32; 4],
    plan: plico_renderer::BackdropGaussian,
}

impl SnapshotKey {
    fn matches_read(self, read: ReadKey) -> bool {
        read.command == self.command
            && read.unchanged_region == Some(self.region)
            && read.sampling.gaussian == Some(self.plan)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ReadKey {
    pub command: usize,
    pub rect: [f32; 4],
    pub sampling: crate::renderer::backdrop::BackdropSampling,
    pub capture_region: [u32; 4],
    pub size: [u32; 2],
    pub unchanged_region: Option<[u32; 4]>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Request {
    pub region: [u32; 4],
    pub plan: plico_renderer::BackdropGaussian,
    pub key: Option<(plico_renderer::ShaderEffectId, usize)>,
}

impl Request {
    fn snapshot_key(self) -> Option<SnapshotKey> {
        let (effect, command) = self.key?;
        Some(SnapshotKey {
            effect,
            command,
            region: self.region,
            plan: self.plan,
        })
    }

    fn passes(self) -> u64 {
        gaussian_passes(self.plan)
    }

    pub(crate) fn bytes(self) -> u64 {
        let [_, _, width, height] = self.region;
        let area = u64::from(width) * u64::from(height);
        4 * (area + self.passes() * (area / u64::from(self.plan.down).pow(2)))
    }
}

fn gaussian_passes(plan: plico_renderer::BackdropGaussian) -> u64 {
    u64::from(plan.down > 1) + 2 * u64::from(plan.reduced_sigma > 0.)
}

struct Slot {
    size: [u32; 2],
    down: u32,
    used: bool,
    snapshot: wgpu::Texture,
    snapshot_view: wgpu::TextureView,
    reduced: Option<wgpu::Texture>,
    down_bind: Option<wgpu::BindGroup>,
    blur: Option<BackdropWorkspace>,
    snapshot_key: Option<SnapshotKey>,
}

struct BackdropWorkspace {
    axes: Workspace,
    // Keep the pool's weak reference upgradeable while this workspace uses it.
    _temporary: Rc<wgpu::Texture>,
}

pub(crate) struct GaussianBackdrops {
    reduction_shader: wgpu::ShaderModule,
    downsample: [Option<wgpu::ComputePipeline>; 3],
    blur: Blur,
    slots: Vec<Slot>,
    carried: FxHashMap<usize, usize>,
    scratch: FxHashMap<([u32; 2], usize), Weak<wgpu::Texture>>,
    first_available: usize,
    allocations: u64,
    reuses: u64,
    committed: bool,
}

impl GaussianBackdrops {
    pub fn supported(device: &wgpu::Device) -> bool {
        crate::mipmap::MipGenerator::supported(device)
    }

    pub fn new(device: &wgpu::Device) -> Self {
        let reduction_shader = crate::pipeline::shader_module(
            device,
            "Plico fixed backdrop area reduction",
            include_str!("backdrop_gaussian.wgsl").into(),
        );
        Self {
            reduction_shader,
            downsample: [None, None, None],
            blur: Blur::for_backdrop(device),
            slots: Vec::new(),
            carried: FxHashMap::default(),
            scratch: FxHashMap::default(),
            first_available: 0,
            allocations: 0,
            reuses: 0,
            committed: false,
        }
    }

    pub fn prepare_frame(
        &mut self,
        reads: &rustc_hash::FxHashMap<plico_renderer::ShaderEffectId, Option<ReadKey>>,
        mut retained: Option<&mut Vec<usize>>,
    ) {
        self.carried.clear();
        self.first_available = 0;
        self.scratch
            .retain(|_, texture| texture.strong_count() != 0);
        for (index, slot) in self.slots.iter_mut().enumerate() {
            // A skipped reader can carry its snapshot forward when the exact
            // input region stayed clean in the current scene's painter prefix.
            slot.snapshot_key = slot.snapshot_key.filter(|key| {
                self.committed
                    && reads
                        .get(&key.effect)
                        .copied()
                        .flatten()
                        .is_some_and(|read| key.matches_read(read))
            });
            if let Some(key) = slot.snapshot_key {
                self.carried.entry(key.command).or_insert(index);
                if let Some(commands) = &mut retained {
                    commands.push(key.command);
                }
            }
            slot.used = false;
        }
    }

    pub fn start_encoding(&mut self) {
        self.committed = false;
    }

    pub fn commit_frame(&mut self) {
        self.committed = true;
    }

    fn workspace(
        &mut self,
        device: &wgpu::Device,
        source: &wgpu::Texture,
        size: [u32; 2],
        slot: usize,
    ) -> BackdropWorkspace {
        // Only final outputs have readers beyond the two axis dispatches.
        // Rotate intermediates so consecutive captures can overlap instead
        // of waiting for the previous vertical dispatch to finish reading.
        let scratch = self
            .scratch
            .entry((size, slot % MAX_GROUP_MEMBERS))
            .or_default();
        let temporary = scratch.upgrade().unwrap_or_else(|| {
            let texture = Rc::new(self.blur.allocate_intermediate(device, size));
            *scratch = Rc::downgrade(&texture);
            self.allocations += 1;
            texture
        });
        self.allocations += 1;
        let axes = self
            .blur
            .backdrop_workspace(device, source, size, &temporary);
        BackdropWorkspace {
            axes,
            _temporary: temporary,
        }
    }

    fn slot(&mut self, device: &wgpu::Device, size: [u32; 2], down: u32, blurred: bool) -> usize {
        // Claimed slots and slots pinned by a carried snapshot stay
        // unavailable until the next frame. Skip that prefix only once.
        let available = |slot: &Slot| !slot.used && slot.snapshot_key.is_none();
        while self
            .slots
            .get(self.first_available)
            .is_some_and(|slot| !available(slot))
        {
            self.first_available += 1;
        }
        let exact = self.slots[self.first_available..]
            .iter()
            .position(|slot| available(slot) && slot.size == size && slot.down == down)
            .map(|offset| self.first_available + offset);
        if let Some(index) = exact {
            let slot = &mut self.slots[index];
            slot.used = true;
            let allocated_blur = blurred && slot.blur.is_none();
            self.reuses += 1
                + u64::from(slot.reduced.is_some())
                + if blurred && !allocated_blur { 2 } else { 0 };
            if allocated_blur {
                let source = slot.reduced.as_ref().unwrap_or(&slot.snapshot).clone();
                let workspace =
                    self.workspace(device, &source, [size[0] / down, size[1] / down], index);
                self.slots[index].blur = Some(workspace);
            }
            return index;
        }

        let index = self.first_available;
        {
            let snapshot = crate::texture::create_2d(
                device,
                Some("Plico fixed backdrop snapshot"),
                crate::texture::extent_2d(size),
                1,
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            );
            let snapshot_view = snapshot.create_view(&Default::default());
            let reduced_size = [size[0].div_ceil(down), size[1].div_ceil(down)];
            let (reduced, down_bind) = if down > 1 {
                let reduced = crate::texture::create_2d(
                    device,
                    Some("Plico fixed backdrop reduction"),
                    crate::texture::extent_2d(reduced_size),
                    1,
                    wgpu::TextureFormat::Rgba8Unorm,
                    wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
                );
                let pipeline =
                    self.downsample[down.ilog2() as usize - 1].get_or_insert_with(|| {
                        crate::pipeline::compute(
                            device,
                            "Plico fixed backdrop area reduction",
                            &self.reduction_shader,
                            &[("DOWN", f64::from(down))],
                        )
                    });
                let bind = bindings::group(
                    device,
                    Some("Plico fixed backdrop reduction"),
                    &pipeline.get_bind_group_layout(0),
                    [
                        wgpu::BindingResource::TextureView(&snapshot_view),
                        wgpu::BindingResource::TextureView(
                            &reduced.create_view(&Default::default()),
                        ),
                    ],
                );
                (Some(reduced), Some(bind))
            } else {
                (None, None)
            };
            let source = reduced.as_ref().unwrap_or(&snapshot);
            let blur = blurred.then(|| self.workspace(device, source, reduced_size, index));
            let slot = Slot {
                size,
                down,
                used: true,
                snapshot,
                snapshot_view,
                reduced,
                down_bind,
                blur,
                snapshot_key: None,
            };
            self.allocations += 1 + u64::from(down > 1);
            if index == self.slots.len() {
                self.slots.push(slot);
            } else {
                self.slots[index] = slot;
            }
        }
        index
    }

    fn snapshot_index(&self, key: SnapshotKey) -> Option<usize> {
        let &index = self.carried.get(&key.command)?;
        let slot = &self.slots[index];
        (!slot.used && slot.snapshot_key == Some(key)).then_some(index)
    }

    pub fn has_snapshot(&self, request: Request) -> bool {
        request
            .snapshot_key()
            .is_some_and(|key| self.snapshot_index(key).is_some())
    }

    pub fn reuse_snapshot(
        &mut self,
        request: Request,
    ) -> Option<(wgpu::TextureView, wgpu::TextureView)> {
        let index = self.snapshot_index(request.snapshot_key()?)?;
        self.slots[index].used = true;
        let (filtered, original, passes) = self.views(index, request.plan);
        self.reuses += 1 + passes;
        Some((filtered, original))
    }

    pub fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Texture,
        request: Request,
    ) -> (wgpu::TextureView, wgpu::TextureView, u64) {
        let index = self.capture(device, encoder, source, request);
        let passes = request.passes();
        if passes > 0 {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("Plico fixed backdrop Gaussian"),
                ..Default::default()
            });
            self.dispatch(queue, &mut pass, index, request.plan);
        }
        self.views(index, request.plan)
    }

    pub fn encode_group(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Texture,
        requests: &[Request],
    ) -> Vec<(wgpu::TextureView, wgpu::TextureView, u64)> {
        let slots: Vec<_> = requests
            .iter()
            .map(|&request| self.capture(device, encoder, source, request))
            .collect();
        if requests.iter().any(|request| request.passes() > 0) {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("Plico independent backdrop Gaussians"),
                ..Default::default()
            });
            for (&slot, request) in slots.iter().zip(requests) {
                self.dispatch(queue, &mut pass, slot, request.plan);
            }
        }
        slots
            .into_iter()
            .zip(requests)
            .map(|(slot, request)| self.views(slot, request.plan))
            .collect()
    }

    fn capture(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::Texture,
        request: Request,
    ) -> usize {
        let Request { region, plan, .. } = request;
        let [left, top, width, height] = region;
        debug_assert!(matches!(plan.down, 1 | 2 | 4 | 8));
        debug_assert!(width.is_multiple_of(plan.down) && height.is_multiple_of(plan.down));
        let snapshot_key = request.snapshot_key();
        let matching = snapshot_key.and_then(|key| self.snapshot_index(key));
        let index = matching.unwrap_or_else(|| {
            self.slot(device, [width, height], plan.down, plan.reduced_sigma > 0.)
        });
        if matching.is_some() {
            self.reuses += 1 + u64::from(plan.down > 1) + 2 * u64::from(plan.reduced_sigma > 0.);
        }
        let slot = &mut self.slots[index];
        slot.used = true;
        slot.snapshot_key = snapshot_key;
        encoder.copy_texture_to_texture(
            crate::texture::copy_at(source, [left, top, 0]),
            slot.snapshot.as_image_copy(),
            crate::texture::extent_2d([width, height]),
        );
        index
    }

    fn dispatch(
        &mut self,
        queue: &wgpu::Queue,
        pass: &mut wgpu::ComputePass<'_>,
        index: usize,
        plan: plico_renderer::BackdropGaussian,
    ) {
        let slot = &mut self.slots[index];
        if plan.down > 1 {
            pass.set_pipeline(
                self.downsample[plan.down.ilog2() as usize - 1]
                    .as_ref()
                    .unwrap(),
            );
            pass.set_bind_group(0, slot.down_bind.as_ref().unwrap(), &[]);
            pass.dispatch_workgroups(
                (slot.size[0] / plan.down).div_ceil(8),
                (slot.size[1] / plan.down).div_ceil(8),
                1,
            );
        }
        if let Some(workspace) = slot.blur.as_mut().filter(|_| plan.reduced_sigma > 0.) {
            self.blur.dispatch_backdrop_axes(
                queue,
                pass,
                &mut workspace.axes,
                plan.reduced_sigma,
                plan.radius,
            );
        }
    }

    fn views(
        &self,
        index: usize,
        plan: plico_renderer::BackdropGaussian,
    ) -> (wgpu::TextureView, wgpu::TextureView, u64) {
        let slot = &self.slots[index];
        let original = slot.snapshot_view.clone();
        let blurred = slot
            .blur
            .as_ref()
            .filter(|_| plan.reduced_sigma > 0.)
            .map_or_else(|| original.clone(), |work| work.axes.output_view().clone());
        (blurred, original, gaussian_passes(plan))
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.carried.clear();
        self.scratch.clear();
        self.first_available = 0;
        self.committed = false;
    }

    pub fn stats(&self) -> (usize, u64, u64, u64) {
        let mut entries = 0;
        let mut bytes = 0_u64;
        for slot in &self.slots {
            entries += 1;
            bytes += u64::from(slot.size[0]) * u64::from(slot.size[1]) * 4;
            if let Some(reduced) = &slot.reduced {
                entries += 1;
                bytes += u64::from(reduced.width()) * u64::from(reduced.height()) * 4;
            }
            if let Some(blur) = &slot.blur {
                entries += 1;
                bytes +=
                    u64::from(blur.axes.output.width()) * u64::from(blur.axes.output.height()) * 4;
            }
        }
        for (&([width, height], _), texture) in &self.scratch {
            if texture.strong_count() != 0 {
                entries += 1;
                bytes += u64::from(width) * u64::from(height) * 4;
            }
        }
        (entries, bytes, self.allocations, self.reuses)
    }
}
