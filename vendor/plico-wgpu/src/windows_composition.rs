//! A DirectComposition swapchain above the native views in an HWND.

use super::SurfaceHost;
use crate::{Error, Result};
use raw_window_handle::RawWindowHandle;
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::DirectComposition::{
            DCompositionCreateDevice2, IDCompositionDevice, IDCompositionTarget,
            IDCompositionVisual,
        },
        UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongPtrW, WS_EX_NOREDIRECTIONBITMAP},
    },
    core::{IUnknown, Interface},
};

/// A composition branch below the UI swapchain. Use it on the window thread.
#[derive(Clone)]
pub struct WindowsUnderlay {
    /// Device used to construct and commit visuals.
    pub device: IDCompositionDevice,
    /// Branch root that holds the native content visuals.
    pub root: IDCompositionVisual,
}

pub(super) struct Composition {
    underlay: WindowsUnderlay,
    swapchain: IDCompositionVisual,
    _target: IDCompositionTarget,
}

impl Composition {
    pub(super) fn for_window(window: &dyn SurfaceHost) -> Result<Option<Self>> {
        let handle = window.window_handle().map_err(surface_error)?.as_raw();
        let RawWindowHandle::Win32(handle) = handle else {
            return Ok(None);
        };
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        // SAFETY: the HWND is owned by the live SurfaceHost, on the window thread.
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        if style & WS_EX_NOREDIRECTIONBITMAP.0 == 0 {
            return Ok(None);
        }
        // SAFETY: The live HWND and all visuals are used on the same UI thread.
        unsafe {
            let device: IDCompositionDevice =
                DCompositionCreateDevice2(None::<&IUnknown>).map_err(surface_error)?;
            let target = device
                .CreateTargetForHwnd(hwnd, true)
                .map_err(surface_error)?;
            let root = device.CreateVisual().map_err(surface_error)?;
            let underlay = device.CreateVisual().map_err(surface_error)?;
            let swapchain = device.CreateVisual().map_err(surface_error)?;
            root.AddVisual(&underlay, true, None::<&IDCompositionVisual>)
                .map_err(surface_error)?;
            root.AddVisual(&swapchain, true, &underlay)
                .map_err(surface_error)?;
            target.SetRoot(&root).map_err(surface_error)?;
            Ok(Some(Self {
                underlay: WindowsUnderlay {
                    device,
                    root: underlay,
                },
                swapchain,
                _target: target,
            }))
        }
    }

    pub(super) fn create_surface(
        &self,
        instance: &wgpu::Instance,
    ) -> Result<wgpu::Surface<'static>> {
        // SAFETY: wgpu retains the valid DirectComposition visual for the surface lifetime.
        unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CompositionVisual(
                self.swapchain.as_raw(),
            ))
        }
        .map_err(surface_error)
    }

    pub(super) fn commit(&self) -> Result<()> {
        // SAFETY: The device lives on the window's UI thread.
        unsafe { self.underlay.device.Commit() }.map_err(surface_error)
    }

    pub(super) fn underlay(&self) -> WindowsUnderlay {
        self.underlay.clone()
    }
}

fn surface_error(error: impl std::fmt::Display) -> Error {
    Error::Surface {
        message: format!("DirectComposition: {error}"),
    }
}
