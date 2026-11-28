//! Linux, Wayland with layer-shell (KDE Plasma, wlroots compositors): a surface
//! on the overlay layer covering the output, with no input region (mouse and
//! keyboard go through) and no keyboard focus. KWin's screen cast through the
//! portal (the agent's in a person's session) includes it. GNOME has no
//! layer-shell: see `gnome.rs`.

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, Region};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm, registry_handlers,
};
use tiny_skia::Pixmap;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, EventQueue, QueueHandle};

use crate::{Area, Surface};

/// A Wayland session whose compositor has layer-shell.
pub fn available() -> bool {
    let Ok(conn) = Connection::connect_to_env() else { return false };
    let Ok((globals, _queue)) = registry_queue_init::<Probe>(&conn) else { return false };
    globals.contents().with_list(|list| list.iter().any(|g| g.interface == "zwlr_layer_shell_v1"))
}

struct Probe;
impl
    wayland_client::Dispatch<
        wayland_client::protocol::wl_registry::WlRegistry,
        wayland_client::globals::GlobalListContents,
    > for Probe
{
    fn event(
        _: &mut Self,
        _: &wayland_client::protocol::wl_registry::WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &wayland_client::globals::GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

struct State {
    registry: RegistryState,
    output: OutputState,
    shm: Shm,
    layer: LayerSurface,
    pool: SlotPool,
    size: Option<(u32, u32)>,
    closed: bool,
}

pub struct Window {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    _region: Region,
    attached: bool,
}

impl Window {
    pub fn new(_area: Area) -> anyhow::Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init(&conn)?;
        let qh = queue.handle();
        let compositor = CompositorState::bind(&globals, &qh)?;
        let layer_shell = LayerShell::bind(&globals, &qh)?;
        let shm = Shm::bind(&globals, &qh)?;
        let surface = compositor.create_surface(&qh);
        let layer =
            layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("nuvira-annotations"), None);
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, 0);
        let region = Region::new(&compositor)?;
        layer.wl_surface().set_input_region(Some(region.wl_region()));
        layer.commit();
        let pool = SlotPool::new(4, &shm)?;
        let mut state = State {
            registry: RegistryState::new(&globals),
            output: OutputState::new(&globals, &qh),
            shm,
            layer,
            pool,
            size: None,
            closed: false,
        };
        // The first configure gives the size.
        for _ in 0..50 {
            queue.roundtrip(&mut state)?;
            if state.size.is_some() {
                break;
            }
        }
        tracing::info!(size = ?state.size, "drawings window (Wayland, layer-shell)");
        Ok(Self { conn, queue, state, _region: region, attached: false })
    }
}

impl Surface for Window {
    fn place(&mut self, _area: Area) {}

    fn size(&self) -> Option<(u32, u32)> {
        self.state.size
    }

    fn show(&mut self, pixmap: &Pixmap) {
        if self.state.closed {
            return;
        }
        let (w, h) = (pixmap.width(), pixmap.height());
        let Ok((buffer, canvas)) =
            self.state.pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)
        else {
            return;
        };
        // RGBA to ARGB8888 little endian (B, G, R, A), both premultiplied.
        for (d, s) in canvas.as_chunks_mut::<4>().0.iter_mut().zip(pixmap.data().as_chunks::<4>().0) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
        let surface = self.state.layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        if buffer.attach_to(surface).is_ok() {
            self.state.layer.commit();
            self.attached = true;
        }
        let _ = self.conn.flush();
    }

    fn hide(&mut self) {
        if self.attached {
            // No buffer: nothing shown (the surface stays, configured).
            self.state.layer.wl_surface().attach(None, 0, 0);
            self.state.layer.commit();
            let _ = self.conn.flush();
            self.attached = false;
        }
    }

    fn pump(&mut self) {
        let _ = self.conn.flush();
        if let Some(guard) = self.queue.prepare_read() {
            use std::os::fd::AsRawFd;
            let mut fds = [libc_pollfd { fd: guard.connection_fd().as_raw_fd(), events: 1, revents: 0 }];
            // SAFETY: one valid descriptor, no wait.
            let ready = unsafe { poll(fds.as_mut_ptr(), 1, 0) } > 0;
            if ready {
                let _ = guard.read();
            }
        }
        let _ = self.queue.dispatch_pending(&mut self.state);
    }
}

#[repr(C)]
struct libc_pollfd {
    fd: i32,
    events: i16,
    revents: i16,
}

unsafe extern "C" {
    fn poll(fds: *mut libc_pollfd, nfds: u64, timeout: i32) -> i32;
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.closed = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let (w, h) = configure.new_size;
        if w > 0 && h > 0 {
            self.size = Some((w, h));
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_compositor!(State);
delegate_output!(State);
delegate_shm!(State);
delegate_layer!(State);
delegate_registry!(State);
