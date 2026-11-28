//! Linux, X11: an override-redirect window with a 32-bit (ARGB) visual and an
//! empty input shape, so that mouse and keyboard go to what is below. With a
//! compositor the drawings are blended; without one the window's bounding shape
//! follows them (no half transparency then).

use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux,
    EventMask, ImageFormat, Rectangle, StackMode, VisualClass, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::{Area, Surface};

/// An X11 session (not Wayland, where an X client's window would be under
/// everything that is not XWayland).
pub fn available() -> bool {
    if std::env::var("NUVIRA_ANNOTATE_BACKEND").is_ok_and(|b| b == "x11") {
        return std::env::var_os("DISPLAY").is_some();
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
    !wayland && std::env::var_os("DISPLAY").is_some()
}

pub struct Window {
    conn: RustConnection,
    win: u32,
    gc: u32,
    composited: bool,
    mapped: bool,
    area: Area,
    raised: Instant,
    /// The last picture (BGRA) and its size, put again on an exposure.
    last: Option<(Vec<u8>, u16, u16)>,
}

impl Window {
    pub fn new(area: Area) -> anyhow::Result<Self> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = conn.setup().roots[screen_num].clone();
        let visual = screen
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.class == VisualClass::TRUE_COLOR)
            .map(|v| v.visual_id)
            .ok_or_else(|| anyhow::anyhow!("no 32-bit visual"))?;
        let cm_atom = conn.intern_atom(false, format!("_NET_WM_CM_S{screen_num}").as_bytes())?.reply()?.atom;
        let composited = conn.get_selection_owner(cm_atom)?.reply()?.owner != x11rb::NONE;
        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual)?;
        let win = conn.generate_id()?;
        conn.create_window(
            32,
            win,
            screen.root,
            area.left as i16,
            area.top as i16,
            area.width.max(1) as u16,
            area.height.max(1) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                .background_pixel(0)
                .border_pixel(0)
                .override_redirect(1)
                .colormap(colormap)
                .event_mask(EventMask::EXPOSURE),
        )?;
        // No input region: clicks and keys go to the windows below.
        conn.shape_rectangles(shape::SO::SET, shape::SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, win, &CreateGCAux::new())?;
        conn.flush()?;
        tracing::info!(composited, "drawings window (X11)");
        Ok(Self {
            conn,
            win,
            gc,
            composited,
            mapped: false,
            area,
            raised: Instant::now() - Duration::from_secs(10),
            last: None,
        })
    }
}

impl Surface for Window {
    fn place(&mut self, area: Area) {
        self.area = area;
        let _ = self.conn.configure_window(
            self.win,
            &ConfigureWindowAux::new()
                .x(area.left)
                .y(area.top)
                .width(area.width.max(1))
                .height(area.height.max(1)),
        );
        let _ = self.conn.flush();
    }

    fn show(&mut self, pixmap: &Pixmap) {
        let (w, h) = (pixmap.width(), pixmap.height());
        // RGBA to the visual's BGRA (little endian ARGB32), both premultiplied.
        let mut data = pixmap.data().to_vec();
        for p in data.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        if !self.composited {
            // Only the drawn pixels are part of the window.
            let mut rects = Vec::new();
            for y in 0..h {
                let row = &pixmap.data()[(y * w * 4) as usize..((y + 1) * w * 4) as usize];
                let mut x = 0;
                while x < w {
                    if row[(x * 4 + 3) as usize] < 96 {
                        x += 1;
                        continue;
                    }
                    let start = x;
                    while x < w && row[(x * 4 + 3) as usize] >= 96 {
                        x += 1;
                    }
                    rects.push(Rectangle {
                        x: start as i16,
                        y: y as i16,
                        width: (x - start) as u16,
                        height: 1,
                    });
                }
            }
            let _ = self.conn.shape_rectangles(
                shape::SO::SET,
                shape::SK::BOUNDING,
                ClipOrdering::YX_SORTED,
                self.win,
                0,
                0,
                &rects,
            );
        }
        let _ = self.conn.put_image(
            ImageFormat::Z_PIXMAP,
            self.win,
            self.gc,
            w as u16,
            h as u16,
            0,
            0,
            0,
            32,
            &data,
        );
        self.last = Some((data, w as u16, h as u16));
        if !self.mapped {
            let _ = self.conn.map_window(self.win);
            self.mapped = true;
        }
        if self.raised.elapsed() > Duration::from_millis(500) {
            let _ =
                self.conn.configure_window(self.win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            self.raised = Instant::now();
        }
        let _ = self.conn.flush();
    }

    fn hide(&mut self) {
        self.last = None;
        if self.mapped {
            let _ = self.conn.unmap_window(self.win);
            let _ = self.conn.flush();
            self.mapped = false;
        }
    }

    fn pump(&mut self) {
        let mut exposed = false;
        while let Ok(Some(event)) = self.conn.poll_for_event() {
            exposed |= matches!(event, x11rb::protocol::Event::Expose(_));
        }
        // Without a compositor what was covered is gone: the picture again.
        if exposed
            && self.mapped
            && let Some((data, w, h)) = &self.last
        {
            let _ = self.conn.put_image(ImageFormat::Z_PIXMAP, self.win, self.gc, *w, *h, 0, 0, 0, 32, data);
            let _ = self.conn.flush();
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.win);
        let _ = self.conn.flush();
    }
}
