//! The session window opened at real size (owner's decision, 2026-12-03): when
//! the remote screen's size arrives and the whole window fits the work area of
//! the monitor it is on (taskbar, Dock and panels left out), the window takes
//! the remote screen's size in physical pixels and the picture is shown 1:1
//! (`View::actual`), so that text is as sharp as there, also at 125% or 150%
//! scaling here. Otherwise the picture fits the window as before (the window is
//! never maximised by this).
//!
//! Only until the person resizes the window (or chooses fit/real size in the
//! toolbar): from then on the window is theirs for the rest of the session.
//! Not while the remote resolution follows the window (`Adapt`): the two would
//! chase each other. The toolbar is drawn over the picture (a child WebView at
//! the top), so it takes no room of its own.

use std::time::{Duration, Instant};

use tracing::{debug, info};
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::window::Window;

use crate::App;

/// How long a size the viewer asked for (or created the window with) stays
/// pending: until it is seen, or for this long, a size change is taken as the
/// system answering that request (the window manager may apply it in steps or
/// adjust it: a size limit, a Linux window manager placing it). Without a
/// pending request every size change is the person's, at any time: a resize by
/// hand while the toolbar was being created ("connecting...") used to fall in a
/// time window and count as the system's (seen on the NUC, 2026-12-04).
const OWN_RESIZE_GRACE: Duration = Duration::from_millis(1500);

/// Linux: without the desktop's work area (GDK has none), the monitor less this
/// much on each axis (logical pixels): the panels of GNOME (top bar 32, dock 64 on
/// the left), Mint/Cinnamon (panel 40) and KDE (panel 44) take less.
#[cfg(not(any(windows, target_os = "macos")))]
const PANELS_MARGIN: f64 = 80.0;

/// A rectangle of the desktop in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Whether a window whose client area is `remote` (the remote screen, physical
/// pixels) and whose frame adds `frame` (title bar and borders: outer size minus
/// inner size) fits entirely in `work`.
pub fn fits(remote: (u32, u32), frame: (u32, u32), work: Area) -> bool {
    remote.0 > 0
        && remote.1 > 0
        && remote.0.saturating_add(frame.0) <= work.width
        && remote.1.saturating_add(frame.1) <= work.height
}

/// Where a window of outer size `outer` at `at` goes so that it lies inside
/// `work`: moved as little as possible (left/up when it goes past the right or
/// bottom edge, right/down when it starts before the work area).
pub fn place_inside(at: (i32, i32), outer: (u32, u32), work: Area) -> (i32, i32) {
    let axis = |pos: i32, size: u32, start: i32, len: u32| {
        let end = start as i64 + len as i64;
        let mut p = pos as i64;
        if p + size as i64 > end {
            p = end - size as i64;
        }
        p.max(start as i64) as i32
    };
    (axis(at.0, outer.0, work.x, work.width), axis(at.1, outer.1, work.y, work.height))
}

/// The client size a window with client `inner` and frame `frame` must take so
/// that its outer size is no larger than `work`; `None` when it is not larger.
pub fn clamp_inner(inner: (u32, u32), frame: (u32, u32), work: Area) -> Option<(u32, u32)> {
    let w = inner.0.min(work.width.saturating_sub(frame.0));
    let h = inner.1.min(work.height.saturating_sub(frame.1));
    (w > 0 && h > 0 && (w, h) != inner).then_some((w, h))
}

/// What the viewer knows of the window's size (see the module's comment).
#[derive(Debug, Default)]
pub struct AutoSize {
    /// The person resized the window or chose fit/real size: never again.
    pub off: bool,
    /// The sizes the viewer asked for and has not seen yet, oldest first, with
    /// the time they were asked for.
    pending: Vec<(PhysicalSize<u32>, Instant)>,
    /// The inner size the viewer last gave the window.
    expected: Option<PhysicalSize<u32>>,
    /// When the window was created (or the event loop was busy right after it):
    /// for [`OWN_RESIZE_GRACE`] the desktop may still fit it into the work area.
    created: Option<Instant>,
    /// Real size was turned on by this, not by the person: a later remote screen
    /// that does not fit puts the fit back.
    pub set_actual: bool,
    /// The window's inner size before this gave it the remote screen's size: a
    /// later remote screen that does not fit gets it back, instead of a picture
    /// fitted into the small window of a small screen (800x600, then "All
    /// screens" at 2080x1024: seen on PC-LABORATORIO, 2026-12-04).
    pub before: Option<PhysicalSize<u32>>,
}

impl AutoSize {
    /// The inner size the viewer last gave the window (physical pixels).
    pub fn expected(&self) -> Option<PhysicalSize<u32>> {
        self.expected
    }

    /// The window has this size by the viewer's doing (created, or asked for).
    pub fn sized(&mut self, size: PhysicalSize<u32>, now: Instant) {
        self.expected = Some(size);
        if self.pending.last().map(|p| p.0) != Some(size) {
            self.pending.push((size, now));
        }
    }

    /// The window was created with this size (see [`AutoSize::sized`]).
    pub fn created(&mut self, size: PhysicalSize<u32>, now: Instant) {
        self.created = Some(now);
        self.sized(size, now);
    }

    /// The event loop was busy (the toolbar's web views being created, which can
    /// take more than [`OWN_RESIZE_GRACE`] on a slow PC): the size changes for the
    /// pending requests have not been seen yet, so their time starts now.
    pub fn busy_until(&mut self, now: Instant) {
        for (_, at) in &mut self.pending {
            *at = now;
        }
        if let Some(created) = &mut self.created {
            *created = now;
        }
    }

    /// [`AutoSize::resized`], for a window whose new size is not the person's
    /// when `by_system` says so: within [`OWN_RESIZE_GRACE`] of its creation, a
    /// window maximised or filling the work area on a side was fitted there by
    /// the desktop. GNOME (Mutter) narrows a new 1280x720 window to the work area
    /// of a 1280x800 screen with the dock (1213x720) about 0.4 s after it was
    /// made, after the size it was made with was seen: taken for the person's, it
    /// kept the window from real size (Ubuntu VM, 2026-12-14).
    pub fn resized_by(
        &mut self,
        size: PhysicalSize<u32>,
        now: Instant,
        by_system: impl FnOnce() -> bool,
    ) -> bool {
        let new_window = self.created.is_some_and(|at| now.saturating_duration_since(at) < OWN_RESIZE_GRACE);
        if !self.resized(size, now) {
            return false;
        }
        if new_window && by_system() {
            self.off = false;
            self.expected = Some(size);
            debug!(width = size.width, height = size.height, "a new window fitted by the desktop");
            return false;
        }
        true
    }
    /// A size change of the window: true when it is the person's (the first one
    /// turns this off). Minimised windows (0x0), a size the viewer asked for and,
    /// while a request of the viewer is pending, another size (the system on its
    /// way to it, or adjusting it) are not. With nothing pending, any other size
    /// is the person's, however soon it comes. Windows creates the window at a
    /// default size first (1424x714 on the NUC) and gives it the one asked for
    /// right after: both arrive as size changes.
    pub fn resized(&mut self, size: PhysicalSize<u32>, now: Instant) -> bool {
        self.pending.retain(|(_, at)| now.saturating_duration_since(*at) < OWN_RESIZE_GRACE);
        if self.off || size.width == 0 || size.height == 0 {
            return false;
        }
        if let Some(i) = self.pending.iter().position(|(s, _)| *s == size) {
            // Seen: this request and the older ones are answered.
            self.pending.drain(..=i);
            self.expected = Some(size);
            return false;
        }
        if self.expected == Some(size) {
            return false;
        }
        if !self.pending.is_empty() {
            // On the way to a request, or the system's adjusted answer to it: the
            // request stays pending until it is seen or its time is over.
            self.expected = Some(size);
            return false;
        }
        self.off = true;
        true
    }
}

impl App {
    /// The remote screen is `width`x`height` (a connection, another screen, another
    /// resolution): the window at real size if it fits, see the module's comment.
    pub(crate) fn auto_real_size(&mut self, width: u32, height: u32) {
        let adapting = self.adapt.wanted && self.adapt.available && self.adapt.allowed;
        if self.auto_size.off || adapting || width == 0 || height == 0 {
            return;
        }
        let Some(window) = self.window.clone() else { return };
        if window.fullscreen().is_some() || window.is_minimized() == Some(true) {
            return;
        }
        // Maximised by the system, not by the person (that would have turned this
        // off): GNOME maximises a new window larger than its work area (seen on a
        // 1280x800 VM, 2026-12-04).
        let maximized = window.is_maximized();
        let (inner, outer) = (window.inner_size(), window.outer_size());
        let frame = (outer.width.saturating_sub(inner.width), outer.height.saturating_sub(inner.height));
        let work = work_area(&window);
        let fit = work.is_some_and(|work| fits((width, height), frame, work));
        info!(width, height, frame = ?frame, work = ?work, fit, maximized, "window at real size?");
        if fit && let Some(work) = work {
            let size = PhysicalSize::new(width, height);
            if maximized {
                self.auto_size.sized(inner, Instant::now());
                window.set_maximized(false);
            }
            if inner != size || maximized {
                if self.auto_size.before.is_none() && !maximized {
                    self.auto_size.before = Some(inner);
                }
                self.auto_size.sized(size, Instant::now());
                if let Some(now) = window.request_inner_size(size) {
                    self.auto_size.sized(now, Instant::now());
                }
            }
            if let Ok(at) = window.outer_position() {
                let outer = (width + frame.0, height + frame.1);
                let to = place_inside((at.x, at.y), outer, work);
                if to != (at.x, at.y) {
                    debug!(?to, "window moved inside the work area");
                    window.set_outer_position(PhysicalPosition::new(to.0, to.1));
                }
            }
            if !self.view.actual {
                self.view.actual = true;
                self.auto_size.set_actual = true;
                self.apply_view();
            }
            info!("window opened at real size ({width}x{height}, 1:1)");
        } else {
            if std::mem::take(&mut self.auto_size.set_actual) {
                // A larger screen than the one the window was made for: fit again.
                self.view.actual = false;
                self.apply_view();
                info!("the remote screen does not fit: picture fitted to the window");
            }
            // The window had a small screen's size: the size it had before.
            if let Some(before) = self.auto_size.before.take()
                && before != inner
                && !maximized
            {
                info!(from = ?(inner.width, inner.height), to = ?(before.width, before.height), "window back to its size before real size");
                self.auto_size.sized(before, Instant::now());
                if let Some(now) = window.request_inner_size(before) {
                    self.auto_size.sized(now, Instant::now());
                }
            }
            self.keep_in_work_area();
        }
    }

    /// A window the person has not sized is never larger than the work area of
    /// its monitor, and lies inside it: the default size (1280x720 points) is
    /// 1600x900 pixels at 125%, larger than a 1366x768 screen (seen on a laptop,
    /// 2026-12-04). Called when the window is created and when the remote screen
    /// does not fit.
    pub(crate) fn keep_in_work_area(&mut self) {
        if self.auto_size.off {
            return;
        }
        let Some(window) = self.window.clone() else { return };
        let minimized = window.is_minimized() == Some(true);
        if window.fullscreen().is_some() || window.is_maximized() || minimized {
            return;
        }
        let Some(work) = work_area(&window) else { return };
        let (inner, outer) = (window.inner_size(), window.outer_size());
        let frame = (outer.width.saturating_sub(inner.width), outer.height.saturating_sub(inner.height));
        let mut client = (inner.width, inner.height);
        if let Some((w, h)) = clamp_inner(client, frame, work) {
            info!(from = ?client, to = ?(w, h), work = ?work, "window reduced to the work area");
            let size = PhysicalSize::new(w, h);
            self.auto_size.sized(size, Instant::now());
            if let Some(now) = window.request_inner_size(size) {
                self.auto_size.sized(now, Instant::now());
            }
            client = (w, h);
        }
        if let Ok(at) = window.outer_position() {
            let to = place_inside((at.x, at.y), (client.0 + frame.0, client.1 + frame.1), work);
            if to != (at.x, at.y) {
                debug!(?to, "window moved inside the work area");
                window.set_outer_position(PhysicalPosition::new(to.0, to.1));
            }
        }
    }

    /// The view changed: drawn again, and the agent and the toolbar told.
    fn apply_view(&mut self) {
        if let Some(r) = self.renderer.as_mut() {
            r.set_view(self.view);
            r.render();
        }
        self.send_view_size();
        self.update_toolbar_state();
    }
}

/// Whether the window looks sized by the desktop rather than by the person: it is
/// maximised, or its outer size reaches the work area on a side (the window
/// manager fitting a new window there; 2 pixels of slack for rounding).
pub(crate) fn fitted_by_system(window: &Window) -> bool {
    if window.is_maximized() {
        return true;
    }
    let outer = window.outer_size();
    work_area(window).is_some_and(|work| outer.width + 2 >= work.width || outer.height + 2 >= work.height)
}

/// The work area of the monitor the window is on (Windows: without the taskbar).
#[cfg(windows)]
fn work_area(window: &Window) -> Option<Area> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(win32) = handle.as_raw() else { return None };
    let hwnd = HWND(win32.hwnd.get() as *mut _);
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    // SAFETY: a live window of this thread; `info` has its size set.
    let ok = unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut info).as_bool()
    };
    let r = info.rcWork;
    (ok && r.right > r.left && r.bottom > r.top).then(|| Area {
        x: r.left,
        y: r.top,
        width: (r.right - r.left) as u32,
        height: (r.bottom - r.top) as u32,
    })
}

/// macOS: the screen's visible frame (without the menu bar and the Dock), in
/// physical pixels from the monitor's top-left corner as winit counts it.
/// Not tried on a Mac (no Mac at hand on 2026-12-04).
#[cfg(target_os = "macos")]
fn work_area(window: &Window) -> Option<Area> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let monitor = window.current_monitor()?;
    let (pos, size, scale) = (monitor.position(), monitor.size(), monitor.scale_factor());
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return None };
    // SAFETY: winit's NSView of a live window, on the main thread (the event loop's).
    let view: &objc2_app_kit::NSView = unsafe { appkit.ns_view.cast().as_ref() };
    let screen = view.window()?.screen()?;
    #[allow(unused_unsafe)]
    let (frame, visible) = unsafe { (screen.frame(), screen.visibleFrame()) };
    // AppKit counts from the bottom-left corner, in points.
    let left = (visible.origin.x - frame.origin.x) * scale;
    let top = (frame.origin.y + frame.size.height - (visible.origin.y + visible.size.height)) * scale;
    let (width, height) = (visible.size.width * scale, visible.size.height * scale);
    (width >= 1.0 && height >= 1.0).then(|| Area {
        x: pos.x + left.round() as i32,
        y: pos.y + top.round() as i32,
        width: (width.floor() as u32).min(size.width),
        height: (height.floor() as u32).min(size.height),
    })
}

/// Linux (X11, also through XWayland): the work area GDK knows from the window
/// manager (`_NET_WORKAREA`) for the monitor under the window's centre; else the
/// monitor less [`PANELS_MARGIN`].
#[cfg(not(any(windows, target_os = "macos")))]
fn work_area(window: &Window) -> Option<Area> {
    use gtk::gdk::prelude::MonitorExt;

    let monitor = window.current_monitor()?;
    let (pos, size, scale) = (monitor.position(), monitor.size(), monitor.scale_factor());
    let screen = Area { x: pos.x, y: pos.y, width: size.width, height: size.height };
    if let Some(area) = wm_work_area_rescaled().and_then(|wm| intersect(wm, screen)) {
        return Some(area);
    }
    let from_gdk = window.outer_position().ok().and_then(|at| {
        let outer = window.outer_size();
        let display = gtk::gdk::Display::default()?;
        // GDK counts in its own scale's pixels.
        let centre = (at.x + outer.width as i32 / 2, at.y + outer.height as i32 / 2);
        let probe = display.monitor_at_point(centre.0, centre.1)?;
        let gdk_scale = probe.scale_factor().max(1);
        let gdk_monitor = display.monitor_at_point(centre.0 / gdk_scale, centre.1 / gdk_scale)?;
        let r = gdk_monitor.workarea();
        let s = gdk_monitor.scale_factor().max(1);
        (r.width() > 0 && r.height() > 0).then(|| Area {
            x: r.x() * s,
            y: r.y() * s,
            width: (r.width() * s) as u32,
            height: (r.height() * s) as u32,
        })
    });
    // A work area outside the monitor winit sees (another coordinate space) is
    // not trusted.
    let inside = |a: &Area| {
        a.x >= pos.x
            && a.y >= pos.y
            && a.x as i64 + a.width as i64 <= pos.x as i64 + size.width as i64
            && a.y as i64 + a.height as i64 <= pos.y as i64 + size.height as i64
    };
    if let Some(area) = from_gdk.filter(inside) {
        return Some(area);
    }
    let margin = (PANELS_MARGIN * scale).round() as u32;
    (size.width > margin && size.height > margin).then(|| Area {
        x: pos.x + (margin / 2) as i32,
        y: pos.y + (margin / 2) as i32,
        width: size.width - margin,
        height: size.height - margin,
    })
}

/// The window manager's work area (`_NET_WORKAREA` of the current desktop) in
/// the X screen's pixels, when the window manager gives it in other units:
/// `_NET_DESKTOP_GEOMETRY` should be the X screen's size and is not. KWin
/// (Plasma 6.6 on Wayland, X11 applications scaling themselves), after the
/// display scale is changed during the session, gives both in other units: on a
/// 1920x1200 screen, 100 % → 200 % gave 960x600 and 960x546, 200 % → 150 %
/// 2560x1600 and 2560x1492. GDK takes them for pixels, so at 200 % the work area
/// was a quarter of the screen and a 1024x640 remote screen "did not fit": the
/// window opened maximised with the picture enlarged instead of at real size
/// (Kubuntu VM, 2026-12-21). After a new login at 200 % the work area is in
/// pixels again (1920x1092) while the desktop stays 960x600: a work area that
/// does not lie inside the desktop is not in its units and is left to GDK.
/// `None` when the units agree (GDK's answer is then right) or the properties
/// are missing.
#[cfg(not(any(windows, target_os = "macos")))]
fn wm_work_area_rescaled() -> Option<Area> {
    use gtk::gdk;

    let root = gdk::Screen::default()?.root_window()?;
    // GDK counts the root window in its own scale's pixels.
    let gdk_scale = root.scale_factor().max(1) as i64;
    let root_size = (root.width() as i64 * gdk_scale, root.height() as i64 * gdk_scale);
    let cardinals = |name: &str| -> Option<Vec<i64>> {
        let (_, format, data) =
            gdk::property_get(&root, &gdk::Atom::intern(name), &gdk::Atom::intern("CARDINAL"), 0, 1024, 0)?;
        // Format 32 arrives as C longs.
        const LONG: usize = std::mem::size_of::<libc::c_long>();
        if format != 32 {
            return None;
        }
        // c_long is i32 on 32-bit Linux: the cast is needed there.
        #[allow(clippy::unnecessary_cast)]
        let values =
            data.as_chunks::<LONG>().0.iter().map(|c| libc::c_long::from_ne_bytes(*c) as i64).collect();
        Some(values)
    };
    let desktop = cardinals("_NET_DESKTOP_GEOMETRY")?;
    let work = cardinals("_NET_WORKAREA")?;
    let current = cardinals("_NET_CURRENT_DESKTOP").and_then(|v| v.first().copied()).unwrap_or(0);
    let at = usize::try_from(current).ok()?.checked_mul(4)?;
    let work = work.get(at..at + 4).or_else(|| work.get(..4))?;
    rescale_wm_area([work[0], work[1], work[2], work[3]], (*desktop.first()?, *desktop.get(1)?), root_size)
}

/// See [`wm_work_area_rescaled`]: `work` (x, y, width, height) from the window
/// manager's units, in which the desktop is `desktop`, to the X screen's pixels
/// (`root`). `None` when the two sizes agree or a value is unusable.
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
fn rescale_wm_area(work: [i64; 4], desktop: (i64, i64), root: (i64, i64)) -> Option<Area> {
    if desktop == root || desktop.0 <= 0 || desktop.1 <= 0 || root.0 <= 0 || root.1 <= 0 {
        return None;
    }
    // Not in the desktop's units (KWin after a new login: pixels).
    if work[0] < 0 || work[1] < 0 || work[0] + work[2] > desktop.0 || work[1] + work[3] > desktop.1 {
        return None;
    }
    let (fx, fy) = (root.0 as f64 / desktop.0 as f64, root.1 as f64 / desktop.1 as f64);
    let [x, y, w, h] = work.map(|v| v as f64);
    let (x0, y0) = ((x * fx).round().max(0.0), (y * fy).round().max(0.0));
    let (x1, y1) = (((x + w) * fx).round().min(root.0 as f64), ((y + h) * fy).round().min(root.1 as f64));
    (x1 > x0 && y1 > y0).then_some(Area {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

/// The part of `a` inside `b`, if any.
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
fn intersect(a: Area, b: Area) -> Option<Area> {
    let (x0, y0) = (a.x.max(b.x) as i64, a.y.max(b.y) as i64);
    let x1 = (a.x as i64 + a.width as i64).min(b.x as i64 + b.width as i64);
    let y1 = (a.y as i64 + a.height as i64).min(b.y as i64 + b.height as i64);
    (x1 > x0 && y1 > y0).then_some(Area {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as u32,
        height: (y1 - y0) as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1920x1080 monitor, 48 px taskbar at the bottom.
    const WORK: Area = Area { x: 0, y: 0, width: 1920, height: 1032 };
    /// Windows 11 at 100%: 8 px invisible borders on three sides, 31 px title bar.
    const FRAME: (u32, u32) = (16, 39);

    #[test]
    fn a_smaller_screen_fits() {
        assert!(fits((1024, 768), FRAME, WORK));
        assert!(fits((1280, 960), FRAME, WORK));
        // Exactly the work area, frame included.
        assert!(fits((1904, 993), FRAME, WORK));
    }

    #[test]
    fn the_same_size_or_larger_does_not() {
        // A screen as large as the monitor: the title bar and the taskbar do not fit.
        assert!(!fits((1920, 1080), FRAME, WORK));
        assert!(!fits((1905, 993), FRAME, WORK));
        assert!(!fits((1904, 994), FRAME, WORK));
        assert!(!fits((2560, 1440), FRAME, WORK));
        // Wide enough but too tall, as "All screens" side by side.
        assert!(!fits((3840, 1080), FRAME, WORK));
    }

    #[test]
    fn scaling_counts_in_physical_pixels() {
        // 150% on a 2880x1620 panel: the work area and the frame in physical pixels.
        let work = Area { x: 0, y: 0, width: 2880, height: 1548 };
        let frame = (24, 58);
        assert!(fits((1920, 1080), frame, work));
        assert!(!fits((2880, 1620), frame, work));
    }

    #[test]
    fn nothing_fits_without_a_size() {
        assert!(!fits((0, 768), FRAME, WORK));
        assert!(!fits((1024, 0), FRAME, WORK));
        assert!(!fits((u32::MAX, 10), (5, 5), WORK));
    }

    #[test]
    fn the_window_is_moved_inside_the_work_area() {
        let outer = (1040, 807);
        // Already inside: not moved.
        assert_eq!(place_inside((100, 100), outer, WORK), (100, 100));
        // Past the right and bottom edges: moved left and up just enough.
        assert_eq!(place_inside((1500, 600), outer, WORK), (880, 225));
        // Before the left/top edges.
        assert_eq!(place_inside((-50, -20), outer, WORK), (0, 0));
        // A second monitor on the right, taskbar on its top.
        let right = Area { x: 1920, y: 40, width: 1920, height: 1040 };
        assert_eq!(place_inside((3500, 0), outer, right), (2800, 40));
    }

    #[test]
    fn a_new_window_is_never_larger_than_the_work_area() {
        // 1280x720 points at 125% on a 1366x768 laptop (taskbar 60 px, frame 18x47).
        let laptop = Area { x: 0, y: 0, width: 1366, height: 708 };
        assert_eq!(clamp_inner((1600, 900), (18, 47), laptop), Some((1348, 661)));
        // Only the axis that is too large changes.
        assert_eq!(clamp_inner((1000, 900), (18, 47), laptop), Some((1000, 661)));
        assert_eq!(clamp_inner((1600, 500), (18, 47), laptop), Some((1348, 500)));
        // Already inside, also exactly: unchanged.
        assert_eq!(clamp_inner((1280, 720), FRAME, WORK), None);
        assert_eq!(clamp_inner((1904, 993), FRAME, WORK), None);
        // A work area smaller than the frame: left alone rather than 0 pixels.
        assert_eq!(clamp_inner((800, 600), (16, 39), Area { x: 0, y: 0, width: 10, height: 10 }), None);
    }

    #[test]
    fn the_persons_resize_turns_it_off() {
        let start = Instant::now();
        let mut auto = AutoSize::default();
        auto.sized(PhysicalSize::new(1280, 720), start);
        // The system adjusting the new window: still the viewer's.
        assert!(!auto.resized(PhysicalSize::new(1282, 720), start + Duration::from_millis(100)));
        // Its own size again, and a minimised window: not the person's.
        let later = start + Duration::from_secs(10);
        assert!(!auto.resized(PhysicalSize::new(1282, 720), later));
        assert!(!auto.resized(PhysicalSize::new(0, 0), later));
        assert!(!auto.off);
        // Any other size after the grace period: the person's, once and for all.
        assert!(auto.resized(PhysicalSize::new(1000, 700), later));
        assert!(auto.off);
        auto.sized(PhysicalSize::new(1024, 768), later);
        assert!(!auto.resized(PhysicalSize::new(800, 600), later + Duration::from_secs(5)));
        assert!(auto.off);
    }

    #[test]
    fn a_new_window_fitted_into_the_work_area_by_the_desktop_is_not_the_persons() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut auto = AutoSize::default();
        // GNOME on a 1280x800 VM with the dock: made at 1280x720, seen, then
        // narrowed to the work area 0.4 s later (2026-12-14).
        auto.created(PhysicalSize::new(1280, 720), ms(0));
        auto.busy_until(ms(300));
        assert!(!auto.resized_by(PhysicalSize::new(1280, 720), ms(320), || true));
        assert!(!auto.resized_by(PhysicalSize::new(1213, 720), ms(700), || true));
        assert!(!auto.off);
        assert_eq!(auto.expected(), Some(PhysicalSize::new(1213, 720)));
        // A size of the person's own, even then, is theirs.
        assert!(auto.resized_by(PhysicalSize::new(1000, 650), ms(800), || false));
        assert!(auto.off);

        // After the grace the same change is the person's (maximised by hand).
        let mut auto = AutoSize::default();
        auto.created(PhysicalSize::new(1280, 720), ms(0));
        assert!(!auto.resized_by(PhysicalSize::new(1280, 720), ms(20), || true));
        assert!(
            auto.resized_by(PhysicalSize::new(1213, 720), ms(1600), || panic!("not asked after the grace"))
        );
        assert!(auto.off);
    }

    #[test]
    fn a_resize_by_hand_counts_as_soon_as_the_window_has_its_size() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut auto = AutoSize::default();
        // Windows: created at a default size, then the one asked for (seen on the NUC).
        auto.sized(PhysicalSize::new(1280, 720), ms(0));
        assert!(!auto.resized(PhysicalSize::new(1424, 714), ms(1300)));
        assert!(!auto.resized(PhysicalSize::new(1280, 720), ms(1301)));
        // A resize by hand at once (the toolbar still being created): the person's.
        assert!(auto.resized(PhysicalSize::new(1100, 650), ms(1350)));
        assert!(auto.off);
    }

    #[test]
    fn the_viewers_request_answered_then_the_person_at_once() {
        let start = Instant::now();
        let mut auto = AutoSize::default();
        auto.sized(PhysicalSize::new(1280, 720), start);
        // The window at real size: the request answered exactly.
        auto.sized(PhysicalSize::new(800, 600), start + Duration::from_millis(10));
        assert!(!auto.resized(PhysicalSize::new(800, 600), start + Duration::from_millis(20)));
        // A drag by hand 30 ms later, well inside the old 1.5 s window: the person's.
        assert!(auto.resized(PhysicalSize::new(820, 610), start + Duration::from_millis(50)));
        assert!(auto.off);
    }

    #[test]
    fn requests_answered_in_steps_or_adjusted_are_the_systems() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut auto = AutoSize::default();
        // GNOME: maximised by the system, then un-maximised and sized by the viewer.
        auto.sized(PhysicalSize::new(1920, 1000), ms(0));
        auto.sized(PhysicalSize::new(800, 600), ms(1));
        // The un-maximised size (unknown to the viewer) on the way...
        assert!(!auto.resized(PhysicalSize::new(1280, 720), ms(30)));
        // ...then the size asked for: both requests answered.
        assert!(!auto.resized(PhysicalSize::new(800, 600), ms(60)));
        assert!(!auto.off);
        // Nothing pending any more: the next change is the person's.
        assert!(auto.resized(PhysicalSize::new(900, 650), ms(90)));

        // A request the system never answers stops being pending after the grace.
        let mut auto = AutoSize::default();
        auto.sized(PhysicalSize::new(800, 600), ms(0));
        assert!(auto.resized(PhysicalSize::new(1000, 700), ms(1600)));
    }

    #[test]
    fn requests_made_while_the_loop_was_busy_wait_from_then() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut auto = AutoSize::default();
        auto.sized(PhysicalSize::new(1280, 720), ms(0));
        // The web views took 3 s; the creation's size changes come after.
        auto.busy_until(ms(3000));
        assert!(!auto.resized(PhysicalSize::new(1424, 714), ms(3050)));
        assert!(!auto.resized(PhysicalSize::new(1280, 720), ms(3051)));
        assert!(auto.resized(PhysicalSize::new(1000, 600), ms(3100)));
    }
    #[test]
    fn an_adjusted_request_stays_pending_until_its_time_is_over() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut auto = AutoSize::default();
        // A window manager keeping a new window inside the screen.
        auto.sized(PhysicalSize::new(1600, 900), ms(0));
        assert!(!auto.resized(PhysicalSize::new(1600, 860), ms(200)));
        assert!(!auto.resized(PhysicalSize::new(1600, 850), ms(400)));
        assert!(!auto.off);
        // The size asked for never came: after the grace, a change is the person's.
        assert!(!auto.resized(PhysicalSize::new(1600, 850), ms(2000)));
        assert!(auto.resized(PhysicalSize::new(1200, 700), ms(2100)));
    }

    #[test]
    fn kwin_work_area_in_its_own_units_is_rescaled() {
        // Plasma 6.6 Wayland, X11 applications scaling themselves, 1920x1200 screen
        // with a 54-point panel at the bottom (Kubuntu VM, 2026-12-21).
        // 200 %: desktop 960x600, work area 960x546.
        assert_eq!(
            rescale_wm_area([0, 0, 960, 546], (960, 600), (1920, 1200)),
            Some(Area { x: 0, y: 0, width: 1920, height: 1092 })
        );
        // 150 %: desktop 2560x1600, work area 2560x1492.
        assert_eq!(
            rescale_wm_area([0, 0, 2560, 1492], (2560, 1600), (1920, 1200)),
            Some(Area { x: 0, y: 0, width: 1920, height: 1119 })
        );
        // A panel on the left, rounding kept inside the screen.
        assert_eq!(
            rescale_wm_area([27, 0, 933, 600], (960, 600), (1920, 1200)),
            Some(Area { x: 54, y: 0, width: 1866, height: 1200 })
        );
        // The 1024x640 remote screen with KDE's 56-pixel title bar now fits.
        let work = rescale_wm_area([0, 0, 960, 546], (960, 600), (1920, 1200)).unwrap();
        assert!(fits((1024, 640), (0, 56), work));
    }

    #[test]
    fn a_work_area_in_screen_pixels_is_left_to_gdk() {
        // GNOME, Cinnamon, KDE at 100 %: the units agree.
        assert_eq!(rescale_wm_area([0, 0, 1280, 746], (1280, 800), (1280, 800)), None);
        // Unusable values.
        assert_eq!(rescale_wm_area([0, 0, 960, 546], (0, 600), (1920, 1200)), None);
        assert_eq!(rescale_wm_area([0, 0, 0, 546], (960, 600), (1920, 1200)), None);
        // KWin after a new login at 200 %: the work area in pixels, the desktop not.
        assert_eq!(rescale_wm_area([0, 0, 1920, 1092], (960, 600), (1920, 1200)), None);
    }

    #[test]
    fn the_work_area_is_cut_to_the_monitor() {
        let screen = Area { x: 1920, y: 0, width: 1280, height: 800 };
        // Two monitors: the desktop's work area spans both.
        let desktop = Area { x: 0, y: 0, width: 3200, height: 1092 };
        assert_eq!(intersect(desktop, screen), Some(Area { x: 1920, y: 0, width: 1280, height: 800 }));
        assert_eq!(intersect(Area { x: 0, y: 0, width: 1920, height: 1092 }, screen), None);
    }
}
