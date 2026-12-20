//! Two GPU slots per Wayland window, following MyGO's Vulkan ring
//! (492277acc). A queue completion releases a slot, not a display callback.
use crate::surface_acquire::Acquire;
use plico_renderer::WakeCallback;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

pub(super) const LIMIT: usize = 2;

#[derive(Default)]
pub(super) struct Flights {
    active: Arc<AtomicUsize>,
    wake: Option<WakeCallback>,
    worker: Option<Acquire<()>>,
    retry: std::cell::Cell<bool>,
}

impl Flights {
    pub(super) fn set_wake(&mut self, wake: WakeCallback) {
        self.retry.set(false);
        self.worker = None;
        self.wake = Some(wake);
    }

    pub(super) fn reset(&mut self) {
        self.retry.set(false);
        self.worker = None;
        self.active = Arc::default();
    }

    pub(super) fn submitted(&self, queue: &wgpu::Queue) {
        queue.on_submitted_work_done(self.completion());
    }

    fn completion(&self) -> impl FnOnce() + Send + 'static + use<> {
        let active = self.active.clone();
        let before = active.fetch_add(1, Ordering::Relaxed);
        debug_assert!(before < LIMIT);
        move || {
            active.fetch_sub(1, Ordering::Release);
        }
    }

    pub(super) fn take_signal(&self) -> bool {
        self.retry.replace(false) | self.worker.as_ref().is_some_and(|w| w.take_signal())
    }

    fn full(&self) -> bool {
        self.active.load(Ordering::Acquire) >= LIMIT
    }

    pub(super) fn ready(&mut self, device: &wgpu::Device) -> bool {
        if !self.full() {
            return true;
        }
        // Dispatch callbacks already satisfied without synchronizing the UI.
        let _ = device.poll(wgpu::PollType::Poll);
        if !self.full() {
            return true;
        }
        // wgpu needs a poll to deliver callbacks even if no further submits
        // occur. Only create a waiter after real backpressure.
        if self.worker.is_none()
            && let Some(wake) = self.wake.clone()
        {
            let device = device.clone();
            self.worker = Acquire::new(move || wait(&device), wake).ok();
        }
        if let Some(worker) = &self.worker {
            // Consume a previous wake before arming the next. It may belong
            // to an earlier pair of frames if an input overtook the wake.
            match worker.take() {
                Ok(None) => return false,
                Ok(Some(())) if !self.full() => return true,
                Ok(Some(())) if matches!(worker.ready(), Ok(false)) => return false,
                _ => {}
            }
        }
        // Standalone windows without an event-loop wake still have a hard cap.
        wait(device);
        if self.full()
            && let Some(wake) = &self.wake
        {
            // A failed worker cannot signal a retry.
            self.worker = None;
            self.retry.set(true);
            wake();
        }
        !self.full()
    }
}

fn wait(device: &wgpu::Device) {
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(std::time::Duration::from_millis(16)),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions_release_one_slot_and_cannot_cross_device_reset() {
        let mut flights = Flights::default();
        let first = flights.completion();
        assert!(!flights.full());
        let second = flights.completion();
        assert!(flights.full());
        first();
        assert!(!flights.full());
        flights.reset();
        let current = flights.completion();
        second();
        assert_eq!(flights.active.load(Ordering::Acquire), 1);
        current();
        assert_eq!(flights.active.load(Ordering::Acquire), 0);
    }
}
