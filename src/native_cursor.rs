use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use plico_desktop::{ExtensionContext, ShellExtension, WakeCallback, WindowResourceKey};
use plico_renderer::{Point, WidgetGeometry};
use raw_window_handle::RawWindowHandle;

const WARP_EDGE: f64 = 32.;
const MIN_WARP_REGION: f64 = 128.;
const WARP_EVENT_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
struct CursorRegion {
    local_to_window: [f64; 6],
    window_to_local: [f64; 6],
    width: f64,
    height: f64,
}

impl CursorRegion {
    fn from_geometry(geometry: WidgetGeometry) -> Option<Self> {
        let width = f64::from(geometry.content_size[0]);
        let height = f64::from(geometry.content_size[1]);
        if !width.is_finite()
            || !height.is_finite()
            || width <= 0.
            || height <= 0.
            || !geometry
                .local_to_window
                .iter()
                .all(|value| value.is_finite())
            || !geometry
                .window_to_local
                .iter()
                .all(|value| value.is_finite())
        {
            return None;
        }
        Some(Self {
            local_to_window: geometry.local_to_window,
            window_to_local: geometry.window_to_local,
            width,
            height,
        })
    }

    fn transform(matrix: [f64; 6], point: (f64, f64)) -> (f64, f64) {
        (
            matrix[0] * point.0 + matrix[2] * point.1 + matrix[4],
            matrix[1] * point.0 + matrix[3] * point.1 + matrix[5],
        )
    }

    fn recenter_target(&self, window_position: Point) -> Option<((f64, f64), (f64, f64))> {
        if self.width < MIN_WARP_REGION || self.height < MIN_WARP_REGION {
            return None;
        }
        let local = Self::transform(self.window_to_local, (window_position.x, window_position.y));
        let near_edge = local.0 <= WARP_EDGE
            || local.1 <= WARP_EDGE
            || local.0 >= self.width - WARP_EDGE
            || local.1 >= self.height - WARP_EDGE;
        if !near_edge
            || local.0 < 0.
            || local.1 < 0.
            || local.0 > self.width
            || local.1 > self.height
        {
            return None;
        }
        let local_target = (self.width * 0.5, self.height * 0.5);
        Some((
            Self::transform(self.local_to_window, local_target),
            local_target,
        ))
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingWarp {
    local_target: (f64, f64),
    expires: Instant,
}

#[derive(Clone, Default)]
pub struct CursorVisibilityControl {
    hidden: Arc<AtomicBool>,
    relative: Arc<AtomicBool>,
    region: Arc<Mutex<Option<CursorRegion>>>,
    pending_warp: Arc<Mutex<Option<PendingWarp>>>,
}

impl CursorVisibilityControl {
    pub fn set_hidden(&self, hidden: bool) {
        self.hidden.store(hidden, Ordering::Release);
    }

    fn hidden(&self) -> bool {
        self.hidden.load(Ordering::Acquire)
    }

    pub fn set_relative(&self, relative: bool) {
        self.relative.store(relative, Ordering::Release);
        if !relative {
            *self.pending_warp.lock().unwrap() = None;
        }
    }

    fn relative(&self) -> bool {
        self.relative.load(Ordering::Acquire)
    }

    pub fn set_region(&self, geometry: WidgetGeometry) {
        *self.region.lock().unwrap() = CursorRegion::from_geometry(geometry);
    }

    fn recenter_target(&self, position: Point) -> Option<((f64, f64), (f64, f64))> {
        let region = *self.region.lock().unwrap();
        region?.recenter_target(position)
    }

    fn expect_warp(&self, local_target: (f64, f64)) {
        *self.pending_warp.lock().unwrap() = Some(PendingWarp {
            local_target,
            expires: Instant::now() + WARP_EVENT_TIMEOUT,
        });
    }

    fn cancel_warp(&self) {
        *self.pending_warp.lock().unwrap() = None;
    }

    pub fn consume_warp(&self, local_position: (f64, f64)) -> bool {
        let mut pending = self.pending_warp.lock().unwrap();
        let Some(warp) = *pending else {
            return false;
        };
        if Instant::now() > warp.expires {
            *pending = None;
            return false;
        }
        let matches = (local_position.0 - warp.local_target.0).abs() <= 2.
            && (local_position.1 - warp.local_target.1).abs() <= 2.;
        if matches {
            *pending = None;
        }
        matches
    }
}

pub struct NativeCursorExtension {
    control: CursorVisibilityControl,
    window: Option<WindowResourceKey>,
    pointer_inside: bool,
    applied_hidden: bool,
    #[cfg(target_os = "linux")]
    display: *mut core::ffi::c_void,
}

impl NativeCursorExtension {
    pub fn new(control: CursorVisibilityControl) -> Self {
        Self {
            control,
            window: None,
            pointer_inside: false,
            applied_hidden: false,
            #[cfg(target_os = "linux")]
            display: core::ptr::null_mut(),
        }
    }

    fn sync(&mut self, context: &ExtensionContext<'_>) {
        let hidden = self.pointer_inside && self.control.hidden();
        if hidden == self.applied_hidden {
            return;
        }
        let Some(window) = self.window else {
            return;
        };
        let Some(handle) = context.window_handle(window) else {
            return;
        };
        if platform_set_hidden(self, handle, hidden) {
            self.applied_hidden = hidden;
        }
    }
}

impl ShellExtension for NativeCursorExtension {
    fn initialize(&mut self, _wake: WakeCallback) -> Result<(), String> {
        Ok(())
    }

    fn poll(&mut self, context: &mut ExtensionContext<'_>) {
        self.sync(context);
    }

    fn pointer_moved(
        &mut self,
        window: WindowResourceKey,
        position: Point,
        context: &mut ExtensionContext<'_>,
    ) {
        self.window = Some(window);
        self.pointer_inside = true;
        self.sync(context);
        if !self.applied_hidden || !self.control.relative() {
            return;
        }
        let Some((window_target, local_target)) = self.control.recenter_target(position) else {
            return;
        };
        let Some(handle) = context.window_handle(window) else {
            return;
        };
        let scale = context.window_scale_factor(window).unwrap_or(1.);
        self.control.expect_warp(local_target);
        if !platform_warp(handle, position, window_target, scale) {
            self.control.cancel_warp();
        }
    }

    fn pointer_left(&mut self, window: WindowResourceKey, context: &mut ExtensionContext<'_>) {
        self.window = Some(window);
        self.pointer_inside = false;
        self.sync(context);
    }

    fn shutdown(&mut self, context: &mut ExtensionContext<'_>) {
        self.control.set_hidden(false);
        self.control.set_relative(false);
        self.pointer_inside = false;
        self.sync(context);
        #[cfg(target_os = "linux")]
        if !self.display.is_null() {
            unsafe { XCloseDisplay(self.display) };
            self.display = core::ptr::null_mut();
        }
    }
}

#[cfg(target_os = "linux")]
fn platform_warp(handle: RawWindowHandle, _current: Point, target: (f64, f64), scale: f64) -> bool {
    let window = match handle {
        RawWindowHandle::Xlib(handle) => handle.window as core::ffi::c_ulong,
        RawWindowHandle::Xcb(handle) => core::ffi::c_ulong::from(handle.window.get()),
        _ => return false,
    };
    let display = unsafe { XOpenDisplay(core::ptr::null()) };
    if display.is_null() {
        return false;
    }
    let scale = if scale.is_finite() && scale > 0. {
        scale
    } else {
        1.
    };
    let x = (target.0 * scale)
        .round()
        .clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    let y = (target.1 * scale)
        .round()
        .clamp(i32::MIN as f64, i32::MAX as f64) as i32;
    unsafe {
        XWarpPointer(display, 0, window, 0, 0, 0, 0, x, y);
        XFlush(display);
        XCloseDisplay(display);
    }
    true
}

#[cfg(windows)]
fn platform_warp(handle: RawWindowHandle, _current: Point, target: (f64, f64), scale: f64) -> bool {
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

    let RawWindowHandle::Win32(handle) = handle else {
        return false;
    };
    let scale = if scale.is_finite() && scale > 0. {
        scale
    } else {
        1.
    };
    let mut point = POINT {
        x: (target.0 * scale)
            .round()
            .clamp(i32::MIN as f64, i32::MAX as f64) as i32,
        y: (target.1 * scale)
            .round()
            .clamp(i32::MIN as f64, i32::MAX as f64) as i32,
    };
    let hwnd = HWND(handle.hwnd.get() as *mut core::ffi::c_void);
    unsafe { ClientToScreen(hwnd, &mut point).as_bool() && SetCursorPos(point.x, point.y).is_ok() }
}

#[cfg(target_os = "macos")]
fn platform_warp(
    _handle: RawWindowHandle,
    current: Point,
    target: (f64, f64),
    _scale: f64,
) -> bool {
    let event = unsafe { CGEventCreate(core::ptr::null()) };
    if event.is_null() {
        return false;
    }
    let global = unsafe { CGEventGetLocation(event) };
    unsafe { CFRelease(event.cast_const()) };
    let target = CGPoint {
        x: global.x + target.0 - current.x,
        y: global.y + target.1 - current.y,
    };
    unsafe { CGWarpMouseCursorPosition(target) == 0 }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn platform_warp(
    _handle: RawWindowHandle,
    _current: Point,
    _target: (f64, f64),
    _scale: f64,
) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn platform_set_hidden(
    extension: &mut NativeCursorExtension,
    handle: RawWindowHandle,
    hidden: bool,
) -> bool {
    let window = match handle {
        RawWindowHandle::Xlib(handle) => handle.window as core::ffi::c_ulong,
        RawWindowHandle::Xcb(handle) => core::ffi::c_ulong::from(handle.window.get()),
        _ => return false,
    };
    if extension.display.is_null() {
        extension.display = unsafe { XOpenDisplay(core::ptr::null()) };
    }
    if extension.display.is_null() {
        return false;
    }
    unsafe {
        if hidden {
            XFixesHideCursor(extension.display, window);
        } else {
            XFixesShowCursor(extension.display, window);
        }
        XFlush(extension.display);
    }
    true
}

#[cfg(windows)]
fn platform_set_hidden(
    _extension: &mut NativeCursorExtension,
    _handle: RawWindowHandle,
    hidden: bool,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::ShowCursor;
    unsafe {
        ShowCursor(!hidden);
    }
    true
}

#[cfg(target_os = "macos")]
fn platform_set_hidden(
    _extension: &mut NativeCursorExtension,
    _handle: RawWindowHandle,
    hidden: bool,
) -> bool {
    let display = unsafe { CGMainDisplayID() };
    unsafe {
        if hidden {
            CGDisplayHideCursor(display);
        } else {
            CGDisplayShowCursor(display);
        }
    }
    true
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn platform_set_hidden(
    _extension: &mut NativeCursorExtension,
    _handle: RawWindowHandle,
    _hidden: bool,
) -> bool {
    false
}

#[cfg(target_os = "linux")]
#[link(name = "X11")]
unsafe extern "C" {
    fn XOpenDisplay(name: *const core::ffi::c_char) -> *mut core::ffi::c_void;
    fn XCloseDisplay(display: *mut core::ffi::c_void) -> core::ffi::c_int;
    fn XFlush(display: *mut core::ffi::c_void) -> core::ffi::c_int;
    fn XWarpPointer(
        display: *mut core::ffi::c_void,
        source: core::ffi::c_ulong,
        destination: core::ffi::c_ulong,
        source_x: core::ffi::c_int,
        source_y: core::ffi::c_int,
        source_width: core::ffi::c_uint,
        source_height: core::ffi::c_uint,
        destination_x: core::ffi::c_int,
        destination_y: core::ffi::c_int,
    ) -> core::ffi::c_int;
}

#[cfg(target_os = "linux")]
#[link(name = "Xfixes")]
unsafe extern "C" {
    fn XFixesHideCursor(display: *mut core::ffi::c_void, window: core::ffi::c_ulong);
    fn XFixesShowCursor(display: *mut core::ffi::c_void, window: core::ffi::c_ulong);
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayHideCursor(display: u32) -> i32;
    fn CGDisplayShowCursor(display: u32) -> i32;
    fn CGEventCreate(source: *const core::ffi::c_void) -> *mut core::ffi::c_void;
    fn CGEventGetLocation(event: *const core::ffi::c_void) -> CGPoint;
    fn CGWarpMouseCursorPosition(point: CGPoint) -> i32;
}

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const core::ffi::c_void);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(width: f32, height: f32) -> WidgetGeometry {
        WidgetGeometry {
            content_size: [width, height],
            device_scale: 1.5,
            local_to_window: [1., 0., 0., 1., 100., 50.],
            window_to_local: [1., 0., 0., 1., -100., -50.],
        }
    }

    #[test]
    fn remote_surface_region_recenters_only_near_its_edges() {
        let region = CursorRegion::from_geometry(geometry(800., 600.)).unwrap();
        assert_eq!(
            region.recenter_target(Point { x: 105., y: 200. }),
            Some(((500., 350.), (400., 300.)))
        );
        assert_eq!(region.recenter_target(Point { x: 400., y: 300. }), None);
        assert_eq!(region.recenter_target(Point { x: 99., y: 300. }), None);
        assert!(
            CursorRegion::from_geometry(geometry(100., 100.))
                .unwrap()
                .recenter_target(Point { x: 105., y: 55. })
                .is_none()
        );
    }

    #[test]
    fn synthetic_warp_is_consumed_once_in_surface_local_coordinates() {
        let control = CursorVisibilityControl::default();
        control.expect_warp((400., 300.));
        assert!(!control.consume_warp((399., 296.)));
        assert!(control.consume_warp((401., 299.)));
        assert!(!control.consume_warp((400., 300.)));
    }

    #[test]
    fn leaving_relative_mode_cancels_a_pending_warp() {
        let control = CursorVisibilityControl::default();
        control.set_relative(true);
        control.expect_warp((400., 300.));
        control.set_relative(false);
        assert!(!control.consume_warp((400., 300.)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_cursor_warp_smoke_when_requested() {
        if std::env::var_os("AIRHAND_X11_CURSOR_TEST").is_none() {
            return;
        }
        let display = unsafe { XOpenDisplay(core::ptr::null()) };
        assert!(!display.is_null(), "AIRHAND_X11_CURSOR_TEST needs DISPLAY");
        let root = unsafe { XDefaultRootWindow(display) };
        assert_ne!(root, 0);
        let handle = raw_window_handle::XlibWindowHandle::new(root as u64);
        assert!(platform_warp(
            RawWindowHandle::Xlib(handle),
            Point { x: 0., y: 0. },
            (123., 87.),
            1.,
        ));
        unsafe { XSync(display, 0) };
        let mut root_return = 0;
        let mut child_return = 0;
        let mut root_x = 0;
        let mut root_y = 0;
        let mut window_x = 0;
        let mut window_y = 0;
        let mut mask = 0;
        let queried = unsafe {
            XQueryPointer(
                display,
                root,
                &mut root_return,
                &mut child_return,
                &mut root_x,
                &mut root_y,
                &mut window_x,
                &mut window_y,
                &mut mask,
            )
        };
        unsafe { XCloseDisplay(display) };
        assert_ne!(queried, 0);
        assert_eq!((root_x, root_y), (123, 87));
    }

    #[cfg(target_os = "linux")]
    #[link(name = "X11")]
    unsafe extern "C" {
        fn XDefaultRootWindow(display: *mut core::ffi::c_void) -> core::ffi::c_ulong;
        fn XSync(display: *mut core::ffi::c_void, discard: core::ffi::c_int) -> core::ffi::c_int;
        fn XQueryPointer(
            display: *mut core::ffi::c_void,
            window: core::ffi::c_ulong,
            root_return: *mut core::ffi::c_ulong,
            child_return: *mut core::ffi::c_ulong,
            root_x_return: *mut core::ffi::c_int,
            root_y_return: *mut core::ffi::c_int,
            window_x_return: *mut core::ffi::c_int,
            window_y_return: *mut core::ffi::c_int,
            mask_return: *mut core::ffi::c_uint,
        ) -> core::ffi::c_int;
    }
}
