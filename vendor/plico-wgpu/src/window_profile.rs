//! Diagnostics for a single window submission. Delayed results keep the
//! submission ID even when the next redraw has already started.
use std::{cell::Cell, time::Instant};

/// Receivers run when the window polls its device and presentation queue.
#[derive(Clone, Copy)]
pub struct FrameProbe {
    /// Unique across windows in the recording.
    pub id: u64,
    /// Elapsed GPU milliseconds.
    pub gpu: fn(u64, f64),
    /// Wayland monotonic timestamp and refresh period in ns, or a discarded commit.
    pub display: fn(u64, Option<(u64, u32)>),
}

/// Synchronous CPU measurements inside one window present call.
#[derive(Default)]
pub struct SurfaceTimings {
    /// CPU time converting the retained scene into renderer commands.
    pub scene_prepare_ms: Option<f64>,
    /// Time inside the presentation call after submission and window notification.
    pub queue_present_ms: Option<f64>,
    /// Time spent obtaining a drawable on the calling thread.
    pub acquire_ms: Option<f64>,
    /// True when the physical extent changed, excluding same-size restores.
    pub resized: bool,
    /// Time draining and configuring the swapchain, absent on unchanged frames.
    pub surface_configure_ms: Option<f64>,
    /// Synchronous render and compute pipeline creation on this thread.
    pub pipeline_create_ms: f64,
    /// Configured presentation policy.
    pub present_mode: &'static str,
}

// Pipelines may be built deep inside an effect pass. Background warm-up
// threads have their own counters and never charge the presenting thread.
thread_local! {
    static PIPELINE_MS: Cell<f64> = const { Cell::new(0.) };
}

pub(super) fn take_pipeline_ms() -> f64 {
    PIPELINE_MS.replace(0.)
}

pub(crate) struct PipelineTimer(Instant);

impl PipelineTimer {
    pub(crate) fn start() -> Self {
        Self(Instant::now())
    }
}

impl Drop for PipelineTimer {
    fn drop(&mut self) {
        let ms = self.0.elapsed().as_secs_f64() * 1e3;
        PIPELINE_MS.set(PIPELINE_MS.get() + ms);
    }
}
