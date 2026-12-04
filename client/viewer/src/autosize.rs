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

/// How long after the viewer sized the window (or created it) its size changes
/// are the system's, not the person's: the window manager may apply the request
/// in steps or adjust it (a size limit, a Linux window manager placing it).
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
    /// Until then a size change is the viewer's or the system's.
    grace_until: Option<Instant>,
    /// The inner size the viewer last gave the window.
    expected: Option<PhysicalSize<u32>>,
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
    /// The window has this size by the viewer's doing (created, or asked for).
    pub fn sized(&mut self, size: PhysicalSize<u32>, now: Instant) {
        self.expected = Some(size);
        self.grace_until = Some(now + OWN_RESIZE_GRACE);
    }

    /// A size change of the window: true when it is the person's (the first one
    /// turns this off). Minimised windows (0x0) and the size the viewer asked for
    /// are not; during the grace period the new size is taken as the viewer's.
    pub fn resized(&mut self, size: PhysicalSize<u32>, now: Instant) -> bool {
        if self.off || size.width == 0 || size.height == 0 || self.expected == Some(size) {
            return false;
        }
        if self.grace_until.is_some_and(|until| now < until) {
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
}
