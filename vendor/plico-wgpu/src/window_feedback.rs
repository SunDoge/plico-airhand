//! Presentation timestamps for the exact surface commit, independently of
//! GPU completion. The host owns socket reads. Never roundtrip on the UI thread.
use super::SurfaceHost;
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    protocol::{
        wl_registry::{self, WlRegistry},
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};

#[derive(Default)]
struct State {
    manager: Option<(u32, WpPresentation)>,
    clock: Option<libc::clockid_t>,
    last: Option<(Instant, Duration)>,
    pending: usize,
}

pub(super) struct Feedback {
    state: State,
    queue: EventQueue<State>,
    surface: WlSurface,
    _registry: WlRegistry,
    // Keep the foreign display and surface alive until our proxies are gone.
    _window: Arc<dyn SurfaceHost>,
}

impl Feedback {
    pub(super) fn new(window: Arc<dyn SurfaceHost>) -> Option<Self> {
        let native = window.wayland_surface();
        let (conn, surface) = if let Some((conn, _, surface)) = native {
            (conn.clone(), surface.clone())
        } else {
            Self::foreign_surface(window.as_ref())?
        };
        let queue = conn.new_event_queue();
        let handle = queue.handle();
        let registry = conn.display().get_registry(&handle, ());
        // Reuse an existing registry scan to attach feedback to the first
        // buffer commit without a synchronous request.
        let manager = native.and_then(|(_, globals, _)| {
            globals.contents().with_list(|list| {
                let global = list
                    .iter()
                    .find(|g| g.interface == WpPresentation::interface().name)?;
                Some((
                    global.name,
                    globals.registry().bind(global.name, 1, &handle, ()),
                ))
            })
        });
        Some(Self {
            state: State {
                manager,
                ..State::default()
            },
            queue,
            surface,
            _registry: registry,
            _window: window,
        })
    }

    fn foreign_surface(window: &dyn SurfaceHost) -> Option<(Connection, WlSurface)> {
        let RawDisplayHandle::Wayland(display) = window.display_handle().ok()?.as_raw() else {
            return None;
        };
        let RawWindowHandle::Wayland(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: both handles belong to the same window retained below.
        let (backend, id) = unsafe {
            (
                Backend::from_foreign_display(display.display.as_ptr().cast()),
                ObjectId::from_ptr(WlSurface::interface(), handle.surface.as_ptr().cast()).ok()?,
            )
        };
        let conn = Connection::from_backend(backend);
        let surface = WlSurface::from_id(&conn, id).ok()?;
        Some((conn, surface))
    }

    pub(super) fn sample(&mut self) -> Option<(Instant, Duration)> {
        self.queue.dispatch_pending(&mut self.state).ok()?;
        self.state.last
    }

    pub(super) fn backlogged(&self) -> bool {
        self.state.pending >= super::flights::LIMIT
    }

    pub(super) fn request(&mut self, #[cfg(feature = "profiling")] probe: Tag) {
        #[cfg(not(feature = "profiling"))]
        let probe = ();
        self.sample();
        // Bound outstanding requests even if the compositor stops presenting.
        if !self.backlogged()
            && let Some((_, manager)) = &self.state.manager
        {
            manager.feedback(&self.surface, &self.queue.handle(), probe);
            self.state.pending += 1;
        }
    }
}

impl Drop for Feedback {
    fn drop(&mut self) {
        if let Some((_, manager)) = self.state.manager.take() {
            manager.destroy();
        }
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == WpPresentation::interface().name && state.manager.is_none() => {
                state.manager = Some((name, registry.bind(name, 1, q, ())));
            }
            wl_registry::Event::GlobalRemove { name }
                if state.manager.as_ref().is_some_and(|m| m.0 == name) =>
            {
                if let Some((_, manager)) = state.manager.take() {
                    manager.destroy();
                }
                state.last = None;
                state.clock = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<WpPresentation, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            state.clock = presentation_clock(clk_id);
        }
    }
}

fn presentation_clock(clock: u32) -> Option<libc::clockid_t> {
    let clock = libc::clockid_t::try_from(clock).ok()?;
    matches!(
        clock,
        libc::CLOCK_MONOTONIC | libc::CLOCK_MONOTONIC_RAW | libc::CLOCK_BOOTTIME
    )
    .then_some(clock)
}

fn clock_time(clock: libc::clockid_t) -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: time points to writable storage for a timespec.
    if unsafe { libc::clock_gettime(clock, &mut time) } != 0 {
        return None;
    }
    let seconds = u64::try_from(time.tv_sec).ok()?;
    let nanos = u32::try_from(time.tv_nsec).ok()?;
    (nanos < 1_000_000_000).then(|| Duration::new(seconds, nanos))
}

#[cfg(feature = "profiling")]
type Tag = Option<crate::FrameProbe>;
#[cfg(not(feature = "profiling"))]
type Tag = ();

impl Dispatch<WpPresentationFeedback, Tag> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _probe: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_presentation_feedback::Event;
        match event {
            Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                ..
            } => {
                state.pending -= 1;
                state.last = None;
                let Some(clock) = state.clock else { return };
                if tv_nsec >= 1_000_000_000 {
                    return;
                }
                let sec = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                let stamp = Duration::new(sec, tv_nsec);
                // Only elapsed time can be shared with Instant. In particular
                // Weston's CLOCK_MONOTONIC_RAW may have a different origin.
                let Some(age) = clock_time(clock).and_then(|now| now.checked_sub(stamp)) else {
                    return;
                };
                let Some(at) = Instant::now().checked_sub(age) else {
                    return;
                };
                state.last = Some((at, Duration::from_nanos(refresh.into())));
                #[cfg(feature = "profiling")]
                if let Some(probe) = _probe {
                    let monotonic = if clock == libc::CLOCK_MONOTONIC {
                        Some(stamp)
                    } else {
                        clock_time(libc::CLOCK_MONOTONIC).and_then(|now| now.checked_sub(age))
                    };
                    if let Some(nanos) =
                        monotonic.and_then(|time| u64::try_from(time.as_nanos()).ok())
                    {
                        (probe.display)(probe.id, Some((nanos, refresh)));
                    }
                }
            }
            Event::Discarded => {
                state.pending -= 1;
                #[cfg(feature = "profiling")]
                if let Some(probe) = _probe {
                    (probe.display)(probe.id, None);
                }
            }
            _ => {}
        }
    }
}
