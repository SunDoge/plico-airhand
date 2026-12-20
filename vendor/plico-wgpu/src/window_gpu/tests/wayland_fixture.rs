//! A minimal xdg-toplevel host for testing the renderer's private swapchain.
use crate::SurfaceHost;
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, WaylandDisplayHandle,
    WaylandWindowHandle, WindowHandle,
};
use std::{ptr::NonNull, sync::Arc};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_compositor::WlCompositor, wl_registry::WlRegistry, wl_surface::WlSurface},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::XdgToplevel,
    xdg_wm_base::{self, XdgWmBase},
};

#[derive(Default)]
struct State {
    awaiting: Option<wayland_client::backend::ObjectId>,
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore XdgToplevel);

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        shell: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.awaiting.take_if(|id| *id == surface.id());
        }
    }
}

pub(super) struct Fixture {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    compositor: WlCompositor,
    shell: XdgWmBase,
}

impl Fixture {
    pub fn connect() -> Self {
        let connection = Connection::connect_to_env().unwrap();
        let (globals, queue) = registry_queue_init(&connection).unwrap();
        let handle = queue.handle();
        Self {
            connection,
            queue,
            state: State::default(),
            compositor: globals.bind(&handle, 1..=4, ()).unwrap(),
            shell: globals.bind(&handle, 1..=5, ()).unwrap(),
        }
    }

    pub fn open(&mut self) -> Arc<dyn SurfaceHost> {
        let queue = self.queue.handle();
        let surface = self.compositor.create_surface(&queue, ());
        let xdg = self.shell.get_xdg_surface(&surface, &queue, ());
        let toplevel = xdg.get_toplevel(&queue, ());
        toplevel.set_title("Plico private swapchain test".into());
        xdg.set_window_geometry(0, 0, 96, 64);
        self.state.awaiting = Some(xdg.id());
        surface.commit();
        for _ in 0..10 {
            self.queue.roundtrip(&mut self.state).unwrap();
            if self.state.awaiting.is_none() {
                return Arc::new(Window {
                    connection: self.connection.clone(),
                    surface,
                    xdg,
                    toplevel,
                });
            }
        }
        panic!("Wayland test toplevel was not configured");
    }
}

struct Window {
    connection: Connection,
    surface: WlSurface,
    xdg: XdgSurface,
    toplevel: XdgToplevel,
}

impl HasDisplayHandle for Window {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let pointer = NonNull::new(self.connection.backend().display_ptr().cast())
            .ok_or(HandleError::Unavailable)?;
        // SAFETY: the connection owns the display throughout this borrow.
        Ok(unsafe { DisplayHandle::borrow_raw(WaylandDisplayHandle::new(pointer).into()) })
    }
}

impl HasWindowHandle for Window {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let pointer =
            NonNull::new(self.surface.id().as_ptr().cast()).ok_or(HandleError::Unavailable)?;
        // SAFETY: the fixture keeps the surface alive throughout this borrow.
        Ok(unsafe { WindowHandle::borrow_raw(WaylandWindowHandle::new(pointer).into()) })
    }
}

impl SurfaceHost for Window {
    fn surface_size(&self) -> dpi::PhysicalSize<u32> {
        dpi::PhysicalSize::new(96, 64)
    }
    fn scale_factor(&self) -> f64 {
        1.
    }
    fn show(&self) {}
    fn pre_present_notify(&self) {}
}

impl Drop for Window {
    fn drop(&mut self) {
        self.toplevel.destroy();
        self.xdg.destroy();
        self.surface.destroy();
    }
}
