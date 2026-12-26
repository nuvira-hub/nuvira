//! Drawing without a GPU: YUV → RGB conversion and scaling on the CPU,
//! presentation with `softbuffer` (GDI on Windows).
//!
//! Used for graphics cards that wgpu reaches only through OpenGL: on an Intel
//! HD Graphics 2500 the OpenGL path cost ~23 ms per frame at 1080p.
//! At 1:1 pixels are copied as they are. When the image is shrunk each window pixel
//! averages the brightness of the source pixels at the corners of the area it covers
//! (2x2 samples): picking a single pixel skipped strokes and broke up thin text.
//! Colour stays one sample (half resolution anyway, and the eye notices it less).

use std::num::NonZeroU32;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use nuvira_codec::YuvFrame;
use winit::raw_window_handle::{HandleError, HasWindowHandle, WindowHandle};
use winit::window::Window;

use crate::render::{CursorOverlay, View, Viewport, place};

/// X11: frames presented with one softbuffer surface before it is made again.
/// softbuffer 0.4.8 drops, at every present, the cookie of the request it waits
/// on (`ShmBuffer::begin_wait`); x11rb then keeps its sequence number (8 bytes)
/// for an error check that only an event loop on softbuffer's own connection
/// wrapper would run, and none does: the list grew for the whole session (about
/// 1.7 MB an hour at 60 frames a second plus the holes of its reallocations,
/// review finding F1). A new surface drops the wrapper with its list: at most
/// 240 KB, every 8 minutes or so at 60 frames a second.
const X11_PRESENTS_PER_SURFACE: u32 = 30_000;

pub struct CpuRenderer {
    surface: softbuffer::Surface<Arc<Window>, Arc<Target>>,
    target: Arc<Target>,
    /// Presented with this surface; counted only on X11 (see
    /// [`X11_PRESENTS_PER_SURFACE`]).
    presents: Option<u32>,
    width: u32,
    height: u32,
    /// Last frame received (used to redraw after a resize).
    last: Option<YuvFrame>,
    /// Ready image, the size of the window, in 0x00RRGGBB.
    pixels: Vec<u32>,
    view: View,
    /// The remote pointer drawn on top, and what it covers (to put back).
    cursor: Option<CursorOverlay>,
    under: Vec<(usize, u32)>,
}

impl CpuRenderer {
    pub fn new(window: Arc<Window>) -> Result<Self> {
        Self::on(Target {
            window,
            #[cfg(windows)]
            child: None,
        })
    }

    /// For a window wgpu has drawn on: once a flip-model swap chain has presented on
    /// a window, Windows no longer shows what GDI draws there, also when the swap
    /// chain is gone. A child window that fills it takes the picture instead.
    pub fn after_gpu(window: Arc<Window>) -> Result<Self> {
        Self::on(Target {
            #[cfg(windows)]
            child: Some(child::Child::new(&window)?),
            window,
        })
    }

    fn on(target: Target) -> Result<Self> {
        let size = target.window.inner_size();
        let target = Arc::new(target);
        let surface = new_surface(&target)?;
        let presents = is_x11(&target.window).then_some(0);
        let mut r = Self {
            surface,
            target,
            presents,
            width: 0,
            height: 0,
            last: None,
            pixels: Vec::new(),
            view: View::default(),
            cursor: None,
            under: Vec::new(),
        };
        r.resize(size.width, size.height);
        Ok(r)
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) else { return };
        if self.surface.resize(w, h).is_err() {
            return;
        }
        #[cfg(windows)]
        if let Some(child) = &self.target.child {
            child.resize(width, height);
        }
        self.width = width;
        self.height = height;
        self.pixels = vec![0; width as usize * height as usize];
        if let Some(frame) = self.last.take() {
            self.convert(&frame);
            self.last = Some(frame);
        }
    }

    pub fn upload(&mut self, frame: &YuvFrame) {
        self.convert(frame);
        let last = self.last.get_or_insert_with(YuvFrame::default);
        last.width = frame.width;
        last.height = frame.height;
        last.y.clone_from(&frame.y);
        last.u.clone_from(&frame.u);
        last.v.clone_from(&frame.v);
    }

    pub fn viewport(&self) -> Viewport {
        match &self.last {
            Some(f) => place(f.width, f.height, self.width, self.height, self.view),
            None => Viewport::default(),
        }
    }

    /// New placement: the last frame is converted again.
    pub fn set_view(&mut self, view: View) {
        if view == self.view {
            return;
        }
        self.view = view;
        if let Some(frame) = self.last.take() {
            self.convert(&frame);
            self.last = Some(frame);
        }
    }

    /// The remote pointer drawn on top (`None`: not drawn); whether the picture changes.
    pub fn set_cursor(&mut self, cursor: Option<CursorOverlay>) -> bool {
        let same = match (&self.cursor, &cursor) {
            (None, None) => true,
            (Some(a), Some(b)) => a.shape.serial == b.shape.serial && a.rect == b.rect,
            _ => false,
        };
        if !same {
            self.restore_under();
            self.cursor = cursor;
            self.draw_cursor();
        }
        !same
    }

    fn restore_under(&mut self) {
        for (i, px) in self.under.drain(..) {
            if let Some(p) = self.pixels.get_mut(i) {
                *p = px;
            }
        }
    }

    /// Draws the pointer, scaled like the image, keeping what it covers.
    fn draw_cursor(&mut self) {
        let Some(c) = &self.cursor else { return };
        let vp = self.viewport();
        let s = &c.shape;
        let [rx, ry, rw, rh] = c.rect;
        let (x0, y0) = (vp.x + rx * vp.width, vp.y + ry * vp.height);
        let (w, h) = ((rw * vp.width).max(1.0), (rh * vp.height).max(1.0));
        let (out_w, out_h) = (self.width as i32, self.height as i32);
        for wy in y0.floor() as i32..(y0 + h).ceil() as i32 {
            if wy < 0 || wy >= out_h {
                continue;
            }
            let sy = (((wy as f32 + 0.5 - y0) / h) * s.height as f32) as i32;
            if sy < 0 || sy >= s.height as i32 {
                continue;
            }
            for wx in x0.floor() as i32..(x0 + w).ceil() as i32 {
                if wx < 0 || wx >= out_w {
                    continue;
                }
                let sx = (((wx as f32 + 0.5 - x0) / w) * s.width as f32) as i32;
                if sx < 0 || sx >= s.width as i32 {
                    continue;
                }
                let k = ((sy as u32 * s.width + sx as u32) * 4) as usize;
                let Some(src) = s.rgba.get(k..k + 4) else { continue };
                let a = u32::from(src[3]);
                if a == 0 {
                    continue;
                }
                let i = wy as usize * out_w as usize + wx as usize;
                let Some(dst) = self.pixels.get_mut(i) else { continue };
                self.under.push((i, *dst));
                let blend = |c: u32, shift: u32| (u32::from(src[c as usize]) * a + ((*dst >> shift) & 0xFF) * (255 - a)) / 255;
                *dst = (blend(0, 16) << 16) | (blend(1, 8) << 8) | blend(2, 0);
            }
        }
    }

    fn convert(&mut self, frame: &YuvFrame) {
        self.under.clear();
        self.convert_frame(frame);
        self.draw_cursor();
    }

    fn convert_frame(&mut self, frame: &YuvFrame) {
        let vp = place(frame.width, frame.height, self.width, self.height, self.view);
        let out_w = self.width as usize;
        self.pixels.fill(0);
        let Some((vis, _, _)) = vp.visible(self.width, self.height) else { return };
        let (vx, vy, vw, vh) = (vis.x as usize, vis.y as usize, vis.width as usize, vis.height as usize);
        let cols = footprints(vx, vw, vp.x, vp.width, frame.width as usize);
        let rows = footprints(vy, vh, vp.y, vp.height, frame.height as usize);
        yuv_to_rgb_scaled(frame, &cols, &rows, &mut self.pixels[vy * out_w..(vy + vh) * out_w], out_w, vx);
    }

    pub fn render(&mut self) -> Result<()> {
        if let Some(n) = self.presents.as_mut() {
            *n += 1;
            if *n > X11_PRESENTS_PER_SURFACE {
                *n = 1;
                self.renew_surface();
            }
        }
        let mut buffer = self.surface.buffer_mut().map_err(|e| anyhow!("{e}")).context("buffer")?;
        if buffer.len() == self.pixels.len() {
            buffer.copy_from_slice(&self.pixels);
        }
        buffer.present().map_err(|e| anyhow!("{e}"))
    }

    /// A new softbuffer surface, the size of the old one, in its place (see
    /// [`X11_PRESENTS_PER_SURFACE`]); the old one is kept if that fails. The window
    /// keeps showing the last picture until the next present.
    fn renew_surface(&mut self) {
        let (Some(w), Some(h)) = (NonZeroU32::new(self.width), NonZeroU32::new(self.height)) else { return };
        match new_surface(&self.target).and_then(|mut s| {
            s.resize(w, h).map_err(|e| anyhow!("{e}"))?;
            Ok(s)
        }) {
            Ok(surface) => self.surface = surface,
            Err(e) => tracing::warn!("softbuffer surface not made again: {e:#}"),
        }
    }
}

/// Where the picture goes: the window, or a child window that fills it.
struct Target {
    window: Arc<Window>,
    #[cfg(windows)]
    child: Option<child::Child>,
}

impl HasWindowHandle for Target {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        #[cfg(windows)]
        if let Some(child) = &self.child {
            return Ok(child.handle());
        }
        self.window.window_handle()
    }
}

fn new_surface(target: &Arc<Target>) -> Result<softbuffer::Surface<Arc<Window>, Arc<Target>>> {
    let context = softbuffer::Context::new(target.window.clone()).map_err(|e| anyhow!("{e}"))?;
    softbuffer::Surface::new(&context, target.clone()).map_err(|e| anyhow!("{e}"))
}

#[cfg(windows)]
mod child {
    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{RDW_INTERNALPAINT, RedrawWindow, ValidateRect};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetParent, HTTRANSPARENT, HWND_BOTTOM, RegisterClassW,
        SWP_NOACTIVATE, SWP_NOMOVE, SetWindowPos, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSW, WS_CHILD,
        WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOPARENTNOTIFY, WS_VISIBLE,
    };
    use windows::core::w;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle};
    use winit::window::Window;

    /// A child window that fills `parent`, under the toolbar and the other WebViews;
    /// the mouse and the keyboard go to the parent.
    pub struct Child(HWND);

    // Made, used and destroyed on the window's thread, as the renderer.
    unsafe impl Send for Child {}
    unsafe impl Sync for Child {}

    unsafe extern "system" fn procedure(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        match msg {
            // Uncovered: the viewer draws the picture again.
            WM_PAINT => unsafe {
                let _ = ValidateRect(Some(hwnd), None);
                if let Ok(parent) = GetParent(hwnd) {
                    let _ = RedrawWindow(Some(parent), None, None, RDW_INTERNALPAINT);
                }
                LRESULT(0)
            },
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
    }

    impl Child {
        pub fn new(parent: &Window) -> Result<Self> {
            let handle = parent.window_handle().map_err(|e| anyhow::anyhow!("{e}"))?;
            let RawWindowHandle::Win32(handle) = handle.as_raw() else { anyhow::bail!("not a Win32 window") };
            let size = parent.inner_size();
            let class = w!("NuviraPicture");
            // SAFETY: a class with a procedure of this program (registered once, later
            // calls fail and change nothing), and a child of a window that is alive.
            unsafe {
                let instance = GetModuleHandleW(None).context("GetModuleHandle")?.into();
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    hInstance: instance,
                    lpszClassName: class,
                    ..Default::default()
                });
                let hwnd = CreateWindowExW(
                    WS_EX_NOPARENTNOTIFY,
                    class,
                    None,
                    WS_CHILD | WS_VISIBLE | WS_DISABLED | WS_CLIPSIBLINGS,
                    0,
                    0,
                    size.width as i32,
                    size.height as i32,
                    Some(HWND(handle.hwnd.get() as *mut _)),
                    None,
                    Some(instance),
                    None,
                )
                .context("window for the picture")?;
                let child = Self(hwnd);
                child.resize(size.width, size.height);
                Ok(child)
            }
        }

        pub fn resize(&self, width: u32, height: u32) {
            // SAFETY: this window, alive until dropped.
            let _ = unsafe {
                let flags = SWP_NOACTIVATE | SWP_NOMOVE;
                SetWindowPos(self.0, Some(HWND_BOTTOM), 0, 0, width as i32, height as i32, flags)
            };
        }

        pub fn handle(&self) -> WindowHandle<'_> {
            let hwnd = std::num::NonZeroIsize::new(self.0.0 as isize).expect("a window");
            // SAFETY: valid as long as `self`.
            unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd))) }
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            // SAFETY: made by this thread; gone already if the parent was destroyed.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
}

/// The window is an X11 one (Xlib or XCB display), where softbuffer uses x11rb.
fn is_x11(window: &Window) -> bool {
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    matches!(
        window.display_handle().map(|h| h.as_raw()),
        Ok(RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_))
    )
}

/// For each of `count` window pixels starting at `from`, the first and last source
/// pixel of the area it covers, when the image starts at `start` and is `size`
/// window pixels long for `src` source pixels. At 1:1 or when enlarging they coincide.
fn footprints(from: usize, count: usize, start: f32, size: f32, src: usize) -> Vec<(usize, usize)> {
    let scale = src as f64 / size as f64;
    (from..from + count)
        .map(|w| {
            let at = (w as f64 - start as f64) * scale;
            let first = (at.floor().max(0.0) as usize).min(src - 1);
            let last = (((at + scale).ceil() as usize).saturating_sub(1)).clamp(first, src - 1);
            (first, last)
        })
        .collect()
}

/// Saves a frame as PNG at full resolution.
pub fn write_png(frame: &YuvFrame, path: &std::path::Path) -> Result<()> {
    write_screenshot(frame, None, path)
}

/// Saves a frame as PNG at full resolution, with the remote pointer drawn on it
/// where it is (rectangle as fractions of the image, as the renderer gets it).
pub fn write_screenshot(
    frame: &YuvFrame,
    cursor: Option<&CursorOverlay>,
    path: &std::path::Path,
) -> Result<()> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    anyhow::ensure!(w > 0 && h > 0 && frame.y.len() >= w * h, "no picture");
    let cols: Vec<(usize, usize)> = (0..w).map(|x| (x, x)).collect();
    let rows: Vec<(usize, usize)> = (0..h).map(|y| (y, y)).collect();
    let mut pixels = vec![0u32; w * h];
    yuv_to_rgb_scaled(frame, &cols, &rows, &mut pixels, w, 0);
    if let Some(cursor) = cursor {
        draw_cursor(&mut pixels, w, h, cursor);
    }
    let rgb: Vec<u8> = pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(file, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.write_header()?.write_image_data(&rgb)?;
    Ok(())
}

/// Blends the pointer (straight-alpha RGBA) onto 0RGB pixels, scaled to its
/// rectangle with the nearest pixel.
fn draw_cursor(pixels: &mut [u32], w: usize, h: usize, cursor: &CursorOverlay) {
    let s = &cursor.shape;
    let (sw, sh) = (s.width as usize, s.height as usize);
    if sw == 0 || sh == 0 || s.rgba.len() < sw * sh * 4 {
        return;
    }
    let x0 = (cursor.rect[0] * w as f32).round() as i64;
    let y0 = (cursor.rect[1] * h as f32).round() as i64;
    let cw = ((cursor.rect[2] * w as f32).round() as i64).max(1);
    let ch = ((cursor.rect[3] * h as f32).round() as i64).max(1);
    for dy in 0..ch {
        let y = y0 + dy;
        if y < 0 || y >= h as i64 {
            continue;
        }
        let sy = (dy as usize * sh / ch as usize).min(sh - 1);
        for dx in 0..cw {
            let x = x0 + dx;
            if x < 0 || x >= w as i64 {
                continue;
            }
            let sx = (dx as usize * sw / cw as usize).min(sw - 1);
            let k = (sy * sw + sx) * 4;
            let a = s.rgba[k + 3] as u32;
            if a == 0 {
                continue;
            }
            let dst = &mut pixels[y as usize * w + x as usize];
            let mix = |src: u8, shift: u32| {
                ((src as u32 * a + ((*dst >> shift) & 0xff) * (255 - a)) / 255) << shift
            };
            *dst = mix(s.rgba[k], 16) | mix(s.rgba[k + 1], 8) | mix(s.rgba[k + 2], 0);
        }
    }
}

#[inline(always)]
fn clamp8(v: i32) -> u32 {
    v.clamp(0, 255) as u32
}

/// Converts (BT.601, limited range) and scales: one destination row per `rows`
/// entry and one column per `cols` entry, each the (first, last) source pixel it
/// covers (see `footprints`). Written to `out` from column `x0` with pitch `stride`.
/// Splits the work over several cores.
fn yuv_to_rgb_scaled(
    frame: &YuvFrame,
    cols: &[(usize, usize)],
    rows: &[(usize, usize)],
    out: &mut [u32],
    stride: usize,
    x0: usize,
) {
    let fw = frame.width as usize;
    let cw = fw.div_ceil(2);
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8);
    let rows_per_job = rows.len().div_ceil(threads).max(1);
    std::thread::scope(|s| {
        for (job, chunk) in out.chunks_mut(stride * rows_per_job).enumerate() {
            s.spawn(move || {
                for (i, line) in chunk.chunks_mut(stride).enumerate() {
                    let Some(&(ya, yb)) = rows.get(job * rows_per_job + i) else { break };
                    let row_a = &frame.y[ya * fw..][..fw];
                    let row_b = &frame.y[yb * fw..][..fw];
                    let u_row = &frame.u[(ya / 2) * cw..][..cw];
                    let v_row = &frame.v[(ya / 2) * cw..][..cw];
                    for (dst, &(xa, xb)) in line[x0..x0 + cols.len()].iter_mut().zip(cols) {
                        let luma =
                            (row_a[xa] as i32 + row_a[xb] as i32 + row_b[xa] as i32 + row_b[xb] as i32 + 2)
                                >> 2;
                        let c = 298 * (luma - 16);
                        let d = u_row[xa / 2] as i32 - 128;
                        let e = v_row[xa / 2] as i32 - 128;
                        let r = clamp8((c + 409 * e + 128) >> 8);
                        let g = clamp8((c - 100 * d - 208 * e + 128) >> 8);
                        let b = clamp8((c + 516 * d + 128) >> 8);
                        *dst = (r << 16) | (g << 8) | b;
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // The struct update fills the macOS and Windows fields.
    #[cfg_attr(target_os = "linux", allow(clippy::needless_update))]
    fn colors_and_scaling() {
        // 4x2: left half white, right half pure red (limited BT.601 values).
        let frame = YuvFrame {
            width: 4,
            height: 2,
            y: vec![235, 235, 82, 82, 235, 235, 82, 82],
            u: vec![128, 90],
            v: vec![128, 240],
            ..Default::default()
        };
        // 2x1 destination inside a buffer 3 wide starting at column 1: each pixel
        // covers two source columns of the same colour.
        let cols = footprints(1, 2, 1.0, 2.0, 4);
        assert_eq!(cols, [(0, 1), (2, 3)]);
        let rows = footprints(0, 1, 0.0, 1.0, 2);
        let mut out = vec![0u32; 3];
        yuv_to_rgb_scaled(&frame, &cols, &rows, &mut out, 3, 1);
        assert_eq!(out[0], 0);
        assert_eq!(out[1], 0xffffff);
        let (r, g, b) = (out[2] >> 16, (out[2] >> 8) & 0xff, out[2] & 0xff);
        assert!(r > 250 && g < 5 && b < 5, "red: {r} {g} {b}");
    }
}
