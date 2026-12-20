//! Share the device across compatible windows on one event-loop thread.
//! Lifecycle adapted from MyGO's D3D11 window device pool at 7c453ff0.

use crate::{Error, Renderer, Result, renderer::DevicePipelines};
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex, Weak as SharedWeak,
        atomic::{AtomicBool, Ordering},
    },
};

/// Alternate device creation for a window surface. Return `None` to let Plico open its default device.
pub type WindowDeviceFactory = dyn Fn(
    &wgpu::Instance,
    &wgpu::Surface<'_>,
)
    -> Result<Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)>>;

thread_local! {
    static DEVICE_FACTORY: RefCell<Option<Rc<WindowDeviceFactory>>> = const { RefCell::new(None) };
    static WINDOW_GPU: RefCell<Weak<WindowGpuPool>> = const { RefCell::new(Weak::new()) };
}

pub(super) struct WindowGpuPool {
    pub(super) private: bool,
    pub(super) instance: wgpu::Instance,
    devices: RefCell<Vec<Weak<WindowDevice>>>,
    factory: Option<Rc<WindowDeviceFactory>>,
}

impl WindowGpuPool {
    fn new(display: Option<super::SharedWindow>) -> Self {
        let _span =
            tracing::trace_span!(target: "plico::perf::startup", "startup.wgpu_instance").entered();
        Self {
            private: false,
            instance: wgpu::Instance::new(match display {
                Some(window) => crate::instance_descriptor().with_display_handle(Box::new(window)),
                None => crate::instance_descriptor(),
            }),
            devices: RefCell::new(Vec::new()),
            factory: DEVICE_FACTORY.with(|factory| factory.borrow().clone()),
        }
    }

    #[cfg(all(target_os = "linux", feature = "wayland-presentation"))]
    pub(super) fn with_private_queue<T>(run: impl FnOnce() -> T) -> T {
        struct Restore(Weak<WindowGpuPool>);
        impl Drop for Restore {
            fn drop(&mut self) {
                WINDOW_GPU.with(|slot| slot.replace(std::mem::take(&mut self.0)));
            }
        }
        // A custom factory can keep queue handles outside this thread.
        if DEVICE_FACTORY.with(|factory| factory.borrow().is_some()) || cfg!(feature = "recording")
        {
            return run();
        }
        let mut pool = Self::new(None);
        pool.private = true;
        let pool = Rc::new(pool);
        let _restore = Restore(WINDOW_GPU.with(|slot| slot.replace(Rc::downgrade(&pool))));
        run()
    }

    pub(super) fn current(display: super::SharedWindow) -> Rc<Self> {
        WINDOW_GPU.with(|slot| {
            let mut entry = slot.borrow_mut();
            if let Some(pool) = entry.upgrade() {
                return pool;
            }
            let pool = Rc::new(Self::new(Some(display)));
            *entry = Rc::downgrade(&pool);
            pool
        })
    }

    pub(super) fn with_factory<T>(factory: Rc<WindowDeviceFactory>, run: impl FnOnce() -> T) -> T {
        struct Restore(Option<Rc<WindowDeviceFactory>>, Weak<WindowGpuPool>);
        impl Drop for Restore {
            fn drop(&mut self) {
                DEVICE_FACTORY.with(|slot| slot.replace(self.0.take()));
                WINDOW_GPU.with(|slot| slot.replace(std::mem::take(&mut self.1)));
            }
        }

        let _restore = Restore(
            DEVICE_FACTORY.with(|slot| slot.replace(Some(factory))),
            WINDOW_GPU.with(|slot| slot.take()),
        );
        run()
    }

    pub(super) fn renderer_for(
        &self,
        surface: &wgpu::Surface<'_>,
    ) -> Result<(Rc<WindowDevice>, Renderer)> {
        let (device, compiled_defaults) = self.device_for(surface)?;
        let renderer = Renderer::with_pipelines(
            device.adapter.clone(),
            device.device.clone(),
            device.queue.clone(),
            device.pipelines.clone(),
            compiled_defaults,
        );
        Ok((device, renderer))
    }

    fn device_for(&self, surface: &wgpu::Surface<'_>) -> Result<(Rc<WindowDevice>, bool)> {
        // Drain completed device-loss notifications before testing the weak
        // entries. Polling the instance never waits on another window's frame.
        self.instance.poll_all(false);
        let mut devices = self.devices.borrow_mut();
        let mut compatible = None;
        devices.retain(|entry| {
            let Some(entry) = entry.upgrade().filter(|entry| entry.is_available()) else {
                return false;
            };
            if compatible.is_none() && entry.device.is_surface_supported(surface) {
                compatible = Some(entry);
            }
            true
        });
        if let Some(device) = compatible {
            return Ok((device, false));
        }

        let (adapter, device, queue) = {
            let _span = tracing::trace_span!(target: "plico::perf::startup", "startup.gpu_device")
                .entered();
            let custom = self
                .factory
                .as_ref()
                .map(|factory| factory(&self.instance, surface))
                .transpose()?
                .flatten();
            match custom {
                Some(handles) => handles,
                None => {
                    pollster::block_on(Renderer::request_gpu(&self.instance, Some(surface), false))?
                }
            }
        };
        let loss = Arc::new(DeviceLoss::default());
        let callback = loss.clone();
        device.set_device_lost_callback(move |_, _| callback.report());
        let pipelines = {
            let _span =
                tracing::trace_span!(target: "plico::perf::startup", "startup.pipelines").entered();
            Rc::new(pollster::block_on(DevicePipelines::new(&device))?)
        };
        let device = Rc::new(WindowDevice {
            pipelines,
            adapter,
            device,
            queue,
            loss,
        });
        devices.push(Rc::downgrade(&device));
        Ok((device, true))
    }
}

pub(super) struct WindowDevice {
    pipelines: Rc<DevicePipelines>,
    adapter: wgpu::Adapter,
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    loss: Arc<DeviceLoss>,
}

impl WindowDevice {
    pub(super) fn is_available(&self) -> bool {
        !self.loss.lost.load(Ordering::Acquire)
    }

    pub(super) fn watch_loss(&self, watch: &Arc<LossWatch>) {
        let mut watches = self.loss.watches.lock().unwrap();
        if self.is_available() {
            watches.retain(|watch| watch.strong_count() != 0);
            watches.push(Arc::downgrade(watch));
        } else {
            drop(watches);
            watch.notify();
        }
    }

    pub(super) fn ensure_available(&self) -> Result<()> {
        if self.is_available() {
            Ok(())
        } else {
            Err(Error::Surface {
                message: "window GPU device was lost".into(),
            })
        }
    }
}

#[derive(Default)]
struct DeviceLoss {
    lost: AtomicBool,
    watches: Mutex<Vec<SharedWeak<LossWatch>>>,
}

impl DeviceLoss {
    fn report(&self) {
        self.lost.store(true, Ordering::Release);
        let watches = std::mem::take(&mut *self.watches.lock().unwrap());
        for watch in watches.into_iter().filter_map(|watch| watch.upgrade()) {
            watch.notify();
        }
    }
}

pub(super) struct LossWatch {
    pending: AtomicBool,
    wake: plico_renderer::WakeCallback,
}

impl LossWatch {
    pub(super) fn new(wake: plico_renderer::WakeCallback) -> Self {
        Self {
            pending: AtomicBool::new(false),
            wake,
        }
    }

    fn notify(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }

    pub(super) fn take_signal(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel)
    }
}

#[cfg(all(test, target_os = "linux", feature = "window"))]
#[path = "window_gpu/tests.rs"]
mod tests;
