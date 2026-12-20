//! Optional GPU frame timing with timestamp queries.
//!
//! A frame's root command encoder is bracketed by two empty compute passes that
//! write timestamp query indices 0 and 1. The results are resolved and copied
//! into a readback buffer at the end of the encoder, which is mapped only after
//! submission. Slots are reused, so a frame never waits for GPU completion.

use super::Renderer;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

const SLOTS: usize = 4;
const FOREGROUND_LAYERS: usize = 64;
const OTHER_STAGES: usize = 192;

#[derive(Clone, Copy, Debug, Default)]
pub struct GpuPassTotal {
    pub count: u32,
    pub elapsed_ms: f64,
}

#[derive(Clone, Copy)]
pub(super) enum StageKind {
    Foreground(ForegroundGpuTiming),
    RootColor,
    IsolatedColor,
    Backdrop,
    RootBackdropDraw,
}

pub(super) struct StageStamp {
    queries: wgpu::QuerySet,
    start: u32,
}

impl StageStamp {
    pub(super) fn render(&self) -> wgpu::RenderPassTimestampWrites<'_> {
        wgpu::RenderPassTimestampWrites {
            query_set: &self.queries,
            beginning_of_pass_write_index: Some(self.start),
            end_of_pass_write_index: Some(self.start + 1),
        }
    }

    pub(super) fn begin(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.write_timestamp(&self.queries, self.start);
    }

    pub(super) fn end(&self, encoder: &mut wgpu::CommandEncoder) {
        encoder.write_timestamp(&self.queries, self.start + 1);
    }
    pub(super) fn write_draw_boundary(&self, pass: &mut wgpu::RenderPass<'_>, end: bool) {
        pass.write_timestamp(&self.queries, self.start + u32::from(end));
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ForegroundGpuTiming {
    pub origin: [f32; 2],
    pub size: [u32; 2],
    pub sigma: f32,
    pub elapsed_ms: f64,
}

#[derive(Debug)]
pub struct GpuStageSample {
    pub frame_ms: f64,
    pub foreground: Vec<ForegroundGpuTiming>,
    pub omitted_foreground: u32,
    pub root_color: GpuPassTotal,
    pub isolated_color: GpuPassTotal,
    pub backdrop: Option<GpuPassTotal>,
    /// Direct backdrop-effect draws, included in the root color total.
    pub root_backdrop_draw: Option<GpuPassTotal>,
    pub omitted_other: u32,
}
const MAP_PENDING: u8 = 0;
const MAP_READY: u8 = 1;
const MAP_FAILED: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Recording,
    Pending,
}

#[cfg(feature = "profiling")]
type FrameProbe = (u64, fn(u64, f64));

struct Slot {
    #[cfg(feature = "profiling")]
    probe: Option<FrameProbe>,
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// `MAP_PENDING`, `MAP_READY` or `MAP_FAILED`, updated by the map callback.
    mapped: Arc<AtomicU8>,
    state: SlotState,
    stages: Vec<StageKind>,
    foreground_count: usize,
    omitted_foreground: u32,
    omitted_other: u32,
}

/// Bracket one command encoder at a time, without stalling the CPU.
pub(super) struct GpuTimer {
    #[cfg(feature = "profiling")]
    next_probe: Option<FrameProbe>,
    slots: Vec<Slot>,
    next: usize,
    last_ms: Option<f64>,
    unread: bool,
    stages: bool,
    encoder_timestamps: bool,
    pass_timestamps: bool,
    last_stage_sample: Option<GpuStageSample>,
}

impl GpuTimer {
    pub(super) fn records_stages(&self) -> bool {
        self.stages
    }

    pub(super) fn new(device: &wgpu::Device, stages: bool) -> Option<Self> {
        if !device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let count = if stages {
            (2 + 2 * (FOREGROUND_LAYERS + OTHER_STAGES)) as u32
        } else {
            2
        };
        let buffer_size = u64::from(count) * 8;
        let slots = (0..SLOTS)
            .map(|_| Slot {
                queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("Plico frame budget"),
                    ty: wgpu::QueryType::Timestamp,
                    count,
                }),
                resolve: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("Plico frame budget resolve"),
                    size: buffer_size,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }),
                readback: device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("Plico frame budget readback"),
                    size: buffer_size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                }),
                mapped: Arc::new(AtomicU8::new(MAP_PENDING)),
                #[cfg(feature = "profiling")]
                probe: None,
                state: SlotState::Free,
                stages: Vec::new(),
                foreground_count: 0,
                omitted_foreground: 0,
                omitted_other: 0,
            })
            .collect();
        Some(Self {
            slots,
            #[cfg(feature = "profiling")]
            next_probe: None,
            next: 0,
            last_ms: None,
            unread: false,
            stages,
            encoder_timestamps: device
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS),
            pass_timestamps: device
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES),
            last_stage_sample: None,
        })
    }

    /// Most recently completed frame's GPU time, in milliseconds.
    pub(super) fn last_ms(&self) -> Option<f64> {
        self.last_ms
    }

    /// Reserve a slot and write the opening timestamp into `encoder`.
    pub(super) fn begin(&mut self, encoder: &mut wgpu::CommandEncoder) -> Option<usize> {
        let slot = (0..self.slots.len())
            .map(|offset| (self.next + offset) % self.slots.len())
            .find(|&index| self.slots[index].state == SlotState::Free)?;
        self.next = (slot + 1) % self.slots.len();
        let entry = &mut self.slots[slot];
        entry.state = SlotState::Recording;
        entry.stages.clear();
        entry.foreground_count = 0;
        entry.omitted_foreground = 0;
        entry.omitted_other = 0;
        stamp(encoder, &entry.queries, 0);
        Some(slot)
    }

    /// Close the frame's timestamps and copy them into the readback buffer.
    /// The caller must submit the encoder before calling [`Self::request_map`].
    pub(super) fn end(&mut self, encoder: &mut wgpu::CommandEncoder, slot: usize) {
        let Some(slot) = self.slots.get_mut(slot) else {
            return;
        };
        if slot.state != SlotState::Recording {
            return;
        }
        stamp(encoder, &slot.queries, 1);
        let count = 2 + 2 * slot.stages.len() as u32;
        encoder.resolve_query_set(&slot.queries, 0..count, &slot.resolve, 0);
        encoder.copy_buffer_to_buffer(&slot.resolve, 0, &slot.readback, 0, u64::from(count) * 8);
        slot.state = SlotState::Pending;
    }

    pub(super) fn foreground_pass(
        &mut self,
        slot: usize,
        origin: [f32; 2],
        size: [u32; 2],
        sigma: f32,
    ) -> Option<(wgpu::QuerySet, u32)> {
        let stamp = self.stage(
            slot,
            StageKind::Foreground(ForegroundGpuTiming {
                origin,
                size,
                sigma,
                elapsed_ms: 0.,
            }),
        )?;
        Some((stamp.queries, stamp.start))
    }

    fn stage(&mut self, slot: usize, kind: StageKind) -> Option<StageStamp> {
        let slot = self.slots.get_mut(slot)?;
        if !self.stages
            || slot.state != SlotState::Recording
            || matches!(kind, StageKind::Backdrop) && !self.encoder_timestamps
            || matches!(kind, StageKind::RootBackdropDraw) && !self.pass_timestamps
        {
            return None;
        }
        if matches!(kind, StageKind::Foreground(_)) {
            if slot.foreground_count == FOREGROUND_LAYERS {
                slot.omitted_foreground += 1;
                return None;
            }
            slot.foreground_count += 1;
        } else if slot.stages.len() - slot.foreground_count == OTHER_STAGES {
            slot.omitted_other += 1;
            return None;
        }
        let start = 2 + 2 * slot.stages.len() as u32;
        slot.stages.push(kind);
        Some(StageStamp {
            queries: slot.queries.clone(),
            start,
        })
    }

    /// Ask for the readback bytes after the encoder has been submitted. A
    /// buffer with a pending map cannot be written by a submitted encoder.
    pub(super) fn request_map(&mut self, slot: usize) {
        let Some(slot) = self.slots.get_mut(slot) else {
            return;
        };
        if slot.state != SlotState::Pending {
            return;
        }
        // A prefetched encoder may be submitted by a later redraw.
        #[cfg(feature = "profiling")]
        {
            slot.probe = self.next_probe.take();
        }
        slot.mapped.store(MAP_PENDING, Ordering::Release);
        let mapped = Arc::clone(&slot.mapped);
        slot.readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                mapped.store(
                    if result.is_ok() {
                        MAP_READY
                    } else {
                        MAP_FAILED
                    },
                    Ordering::Release,
                );
            });
    }

    /// Release a slot whose encoder will not be submitted.
    pub(super) fn cancel(&mut self, slot: usize) {
        if let Some(slot) = self.slots.get_mut(slot)
            && slot.state == SlotState::Recording
        {
            slot.state = SlotState::Free;
        }
    }

    /// Release any slot left recording by a failed encode.
    pub(super) fn cancel_recording(&mut self) {
        for slot in &mut self.slots {
            if slot.state == SlotState::Recording {
                slot.state = SlotState::Free;
            }
        }
    }

    /// Poll without waiting and collect any completed timestamps.
    pub(super) fn poll(&mut self, device: &wgpu::Device, timestamp_period: f32) {
        let _ = device.poll(wgpu::PollType::Poll);
        for slot in &mut self.slots {
            if slot.state != SlotState::Pending {
                continue;
            }
            match slot.mapped.load(Ordering::Acquire) {
                MAP_FAILED => {
                    slot.readback.unmap();
                    slot.mapped.store(MAP_PENDING, Ordering::Release);
                    slot.state = SlotState::Free;
                }
                MAP_READY => {
                    let Ok(bytes) = slot.readback.slice(..).get_mapped_range() else {
                        continue;
                    };
                    let elapsed_ms = |offset: usize| {
                        let first =
                            u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap());
                        let last =
                            u64::from_ne_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
                        last.wrapping_sub(first) as f64 * f64::from(timestamp_period) / 1e6
                    };
                    let elapsed = elapsed_ms(0);
                    if self.stages {
                        let mut sample = GpuStageSample {
                            frame_ms: elapsed,
                            foreground: Vec::with_capacity(slot.foreground_count),
                            omitted_foreground: slot.omitted_foreground,
                            root_color: GpuPassTotal::default(),
                            isolated_color: GpuPassTotal::default(),
                            backdrop: self.encoder_timestamps.then(GpuPassTotal::default),
                            root_backdrop_draw: self.pass_timestamps.then(GpuPassTotal::default),
                            omitted_other: slot.omitted_other,
                        };
                        for (index, stage) in slot.stages.iter().enumerate() {
                            let elapsed_ms = elapsed_ms(16 + 16 * index);
                            let total = match *stage {
                                StageKind::Foreground(timing) => {
                                    sample.foreground.push(ForegroundGpuTiming {
                                        elapsed_ms,
                                        ..timing
                                    });
                                    continue;
                                }
                                StageKind::RootColor => &mut sample.root_color,
                                StageKind::IsolatedColor => &mut sample.isolated_color,
                                StageKind::Backdrop => sample.backdrop.as_mut().unwrap(),
                                StageKind::RootBackdropDraw => {
                                    sample.root_backdrop_draw.as_mut().unwrap()
                                }
                            };
                            total.count += 1;
                            total.elapsed_ms += elapsed_ms;
                        }
                        self.last_stage_sample = Some(sample);
                    }
                    drop(bytes);
                    slot.readback.unmap();
                    slot.mapped.store(MAP_PENDING, Ordering::Release);
                    slot.state = SlotState::Free;
                    #[cfg(feature = "profiling")]
                    if let Some((id, report)) = slot.probe.take() {
                        report(id, elapsed);
                    }
                    self.last_ms = Some(elapsed);
                    self.unread = true;
                }
                _ => continue,
            }
        }
    }
}

fn stamp(encoder: &mut wgpu::CommandEncoder, queries: &wgpu::QuerySet, index: u32) {
    let _pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
        label: Some("Plico frame budget marker"),
        timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
            query_set: queries,
            beginning_of_pass_write_index: Some(index),
            end_of_pass_write_index: None,
        }),
    });
}

impl Renderer {
    #[cfg(all(feature = "profiling", feature = "surface"))]
    pub(crate) fn set_frame_probe(&mut self, probe: Option<FrameProbe>) {
        if let Some(timer) = &mut self.gpu_timer {
            timer.next_probe = probe;
        }
    }

    pub fn supports_gpu_timing(&self) -> bool {
        self.gpu_timer.is_some()
    }

    /// Drain the latest completed encoder time once, without blocking.
    /// For one sample per submission, use synchronous offscreen rendering.
    pub fn take_gpu_frame_ms(&mut self) -> Option<f64> {
        let timer = self.gpu_timer.as_mut()?;
        timer.poll(&self.device, self.queue.get_timestamp_period());
        if std::mem::take(&mut timer.unread) {
            timer.last_ms()
        } else {
            None
        }
    }

    /// CPU and GPU work spent on the most recently encoded frame.
    pub fn frame_budget(&self) -> plico_renderer::FrameBudgetSample {
        self.frame_budget
    }

    /// Take the latest completed stage sample when the layer profiler is enabled.
    /// This polls without waiting. A caller that waits for each submitted frame
    /// can consume its sample immediately after the wait.
    pub fn take_gpu_stage_sample(&mut self) -> Option<GpuStageSample> {
        let timer = self.gpu_timer.as_mut().filter(|timer| timer.stages)?;
        timer.poll(&self.device, self.queue.get_timestamp_period());
        timer.last_stage_sample.take()
    }

    /// Collect completed timestamps and reset the frame's CPU stages.
    pub(super) fn poll_gpu_budget(&mut self) {
        let period = self.queue.get_timestamp_period();
        if let Some(timer) = self.gpu_timer.as_mut() {
            timer.cancel_recording();
            let device = &self.device;
            timer.poll(device, period);
            self.frame_budget.gpu_ms = timer.last_ms();
        }
    }

    /// Start timing the root encoder, including child-layer and effect passes.
    /// A separately encoded image-mip prefix remains outside this bracket.
    pub(super) fn begin_gpu_budget(&mut self, encoder: &mut wgpu::CommandEncoder) {
        // Child-layer encoders share the frame's bracket; do not replace the
        // root slot while one is active.
        if self.layer_depth != 0 || self.pending_gpu_slot.is_some() {
            return;
        }
        self.pending_gpu_slot = self
            .gpu_timer
            .as_mut()
            .and_then(|timer| timer.begin(encoder));
    }

    pub(super) fn color_gpu_stamp(&mut self) -> Option<StageStamp> {
        let stage = if self.layer_depth == 0 {
            StageKind::RootColor
        } else {
            StageKind::IsolatedColor
        };
        self.pending_gpu_slot
            .zip(self.gpu_timer.as_mut())
            .and_then(|(slot, timer)| timer.stage(slot, stage))
    }

    pub(super) fn backdrop_gpu_stamp(&mut self) -> Option<StageStamp> {
        self.pending_gpu_slot
            .zip(self.gpu_timer.as_mut())
            .and_then(|(slot, timer)| timer.stage(slot, StageKind::Backdrop))
    }

    pub(super) fn root_backdrop_draw_stamp(&mut self) -> Option<StageStamp> {
        if self.layer_depth != 0 {
            return None;
        }
        self.pending_gpu_slot
            .zip(self.gpu_timer.as_mut())
            .and_then(|(slot, timer)| timer.stage(slot, StageKind::RootBackdropDraw))
    }

    /// Close the root encoder's timestamps before it is submitted.
    pub(super) fn end_gpu_budget(&mut self, encoder: &mut wgpu::CommandEncoder) -> Option<usize> {
        let slot = self.pending_gpu_slot.take()?;
        if let Some(timer) = self.gpu_timer.as_mut() {
            timer.end(encoder, slot);
        }
        Some(slot)
    }

    /// Read back timings only when the encoder was submitted.
    pub(super) fn finish_gpu_budget(&mut self, slot: Option<usize>, submitted: bool) {
        if let (Some(slot), Some(timer)) = (slot, self.gpu_timer.as_mut()) {
            if submitted {
                timer.request_map(slot);
            } else {
                timer.cancel(slot);
            }
        }
    }

    /// Drop a timing slot whose encoder will not be submitted.
    pub(super) fn cancel_gpu_budget(&mut self) {
        if let Some(slot) = self.pending_gpu_slot.take()
            && let Some(timer) = self.gpu_timer.as_mut()
        {
            timer.cancel(slot);
        }
    }
}
