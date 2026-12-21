//! Files dragged out of the remote picture onto this desktop (A15 b).
//!
//! The left button pressed on the picture and the pointer gone out of the window
//! with it held: the agent is asked what is dragged there (`DragOut`). It
//! answers with the files (and cancels the drag on its side), or with none; with
//! files, and the button still held, the window starts a drag of them here
//! (`nuvira_clipboard::drag::start` on Windows and macOS, `drag::Source` on
//! Linux): dropped in a folder they are copied there, their contents asked of
//! the agent as for a paste. Once per press.
//!
//! Linux on a Wayland desktop: the window is X11 through XWayland, and the
//! compositor carries the drag on to its own windows only if the drag's
//! selection was taken while the pointer was still over the window. The answer
//! comes too late for that, so the selection is taken ahead ([`Ahead`]), near
//! the window's edge with the button held after a move (a drag, not a click),
//! and let go if the pointer goes back well inside or at the release.

/// Width of the window's edge where the drag's selection is taken ahead, in
/// logical pixels: room for the pointer's moves while it is taken (a few
/// milliseconds; a fast move is some pixels per millisecond).
pub(crate) const EDGE: f64 = 48.0;
/// How far the pointer moves after the press before the selection is taken
/// ahead (logical pixels): a click near the edge takes nothing.
const DRAG_START: f64 = 6.0;

/// For the drag's selection taken ahead (Linux, Wayland).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ahead {
    /// Take it now.
    Take,
    /// Let it go: not needed.
    LetGo,
}

/// Where a press of the left button is, for the drag out of the window.
#[derive(Default)]
pub(crate) struct DragOut {
    /// The left button is held since a press on the picture.
    left_down: bool,
    /// The question sent for this press, if any.
    asked: Option<u32>,
    next_id: u32,
    /// The drag's selection is taken ahead near the edge: the agent is asked
    /// (it drags out, files allowed) and the window is X11 on Wayland.
    take_ahead: bool,
    /// It is taken for this press.
    armed: bool,
    /// Where the pointer was last, and at the press (window's physical pixels).
    at: (f64, f64),
    pressed_at: (f64, f64),
    /// Linux: the drags of remote files (XDND, on their own thread).
    #[cfg(target_os = "linux")]
    pub(crate) source: nuvira_clipboard::drag::Source,
}

impl DragOut {
    /// The left button pressed (or released) on the window: at the release,
    /// the selection taken ahead is let go.
    pub(crate) fn button(&mut self, down: bool) -> Option<Ahead> {
        self.left_down = down;
        if down {
            self.asked = None;
            self.pressed_at = self.at;
        }
        (!down && std::mem::take(&mut self.armed)).then_some(Ahead::LetGo)
    }

    /// Whether the drag's selection is taken ahead (see [`DragOut::ahead`]).
    pub(crate) fn set_take_ahead(&mut self, on: bool) {
        self.take_ahead = on;
    }

    /// The pointer at `(x, y)` in a window of `width` x `height` (physical
    /// pixels, `scale` per logical one): whether the drag's selection is to be
    /// taken ahead (the button held after a move, near the edge, not asked yet)
    /// or let go (the pointer well inside again). Out of the window it stays.
    pub(crate) fn ahead(&mut self, x: f64, y: f64, width: u32, height: u32, scale: f64) -> Option<Ahead> {
        self.at = (x, y);
        if !inside(x, y, width, height) {
            return None;
        }
        let edge = x.min(y).min(width as f64 - x).min(height as f64 - y);
        let margin = EDGE * scale;
        if self.armed {
            if edge > 2.0 * margin {
                self.armed = false;
                return Some(Ahead::LetGo);
            }
            return None;
        }
        let (px, py) = self.pressed_at;
        let moved = (x - px).hypot(y - py) >= DRAG_START * scale;
        if self.take_ahead && self.left_down && self.asked.is_none() && moved && edge < margin {
            self.armed = true;
            return Some(Ahead::Take);
        }
        None
    }

    /// The pointer moved, in the window (`inside`) or out of it: the number to
    /// ask the agent with when it has just left with the button held.
    pub(crate) fn moved(&mut self, inside: bool) -> Option<u32> {
        if !self.left_down || inside || self.asked.is_some() {
            return None;
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.asked = Some(self.next_id);
        Some(self.next_id)
    }

    /// The agent's answer `id` arrived: whether it is for the press still held.
    pub(crate) fn answered(&mut self, id: u32) -> bool {
        self.left_down && self.asked == Some(id)
    }

    /// macOS: the drag of remote files ended, and the window never got the
    /// release of the button (the drag session had the mouse): whether the
    /// release is still to be sent to the agent (once).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn drag_ended(&mut self) -> bool {
        std::mem::take(&mut self.left_down)
    }

    /// A drag of remote files is running here: Esc is the drag's (it cancels
    /// it), not a key for the remote computer. Windows: the drag's loop takes
    /// the keyboard itself. macOS: the session does not, the window gets it and
    /// tells the drag (`drag::cancel`); its key-up may come just after the end.
    pub(crate) fn takes_escape(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.source.dragging();
        #[cfg(target_os = "macos")]
        return nuvira_clipboard::drag::dragging();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return false;
    }
}

/// Whether `(x, y)` (the window's physical pixels) is inside a window of
/// `width` x `height`.
pub(crate) fn inside(x: f64, y: f64, width: u32, height: u32) -> bool {
    x >= 0.0 && y >= 0.0 && x < width as f64 && y < height as f64
}

/// macOS: the window's content view (`NSView*`), where the drag starts.
#[cfg(target_os = "macos")]
pub(crate) fn ns_view(window: &winit::window::Window) -> Option<*mut std::ffi::c_void> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return None };
    Some(appkit.ns_view.as_ptr())
}

/// Windows: the drag took the mouse, so the window never got the release of the
/// button: it is posted to it, so that winit lets the mouse go (it captured it at
/// the press and counts the buttons held) and the release goes to the agent as
/// any other.
#[cfg(windows)]
pub(crate) fn post_release(window: &winit::window::Window) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_LBUTTONUP};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = window.window_handle() else { return };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else { return };
    let hwnd = HWND(win32.hwnd.get() as *mut _);
    // Coordinates out of the window (-1, -1): the release moves nothing there.
    let lparam = LPARAM(((-1i16 as u16 as u32) | ((-1i16 as u16 as u32) << 16)) as isize);
    // SAFETY: a message posted to a live window of this thread.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), lparam);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_once_per_press_when_leaving_with_the_button_held() {
        let mut d = DragOut::default();
        // Moves without the button: nothing.
        assert_eq!(d.moved(false), None);
        d.button(true);
        assert_eq!(d.moved(true), None);
        let id = d.moved(false).expect("asked");
        // Out and in again during the same press: asked once.
        assert_eq!(d.moved(false), None);
        assert_eq!(d.moved(true), None);
        assert!(d.answered(id));
        assert!(!d.answered(id + 1));
        // Released before the answer: no drag here.
        d.button(false);
        assert!(!d.answered(id));
        // A new press asks again, with a new number.
        d.button(true);
        let next = d.moved(false).expect("asked again");
        assert_ne!(next, id);
        assert!(!d.answered(id));
        assert!(d.answered(next));
    }

    #[test]
    fn the_end_of_a_drag_releases_the_button_once() {
        let mut d = DragOut::default();
        d.button(true);
        let id = d.moved(false).expect("asked");
        assert!(d.answered(id));
        // The drag session had the mouse: the release is sent once.
        assert!(d.drag_ended());
        assert!(!d.drag_ended());
        assert!(!d.answered(id));
        // Released in the window before the drag ended: nothing more to send.
        d.button(true);
        d.button(false);
        assert!(!d.drag_ended());
    }

    #[test]
    fn the_selection_is_taken_ahead_near_the_edge_while_dragging() {
        let mut d = DragOut::default();
        d.set_take_ahead(true);
        let ahead = |d: &mut DragOut, x: f64, y: f64| d.ahead(x, y, 800, 600, 1.0);
        // No button: nothing.
        assert_eq!(ahead(&mut d, 790.0, 300.0), None);
        // A press near the edge, then a move of less than a drag: nothing.
        assert_eq!(ahead(&mut d, 780.0, 300.0), None);
        assert_eq!(d.button(true), None);
        assert_eq!(ahead(&mut d, 783.0, 302.0), None);
        // A drag: taken, once.
        assert_eq!(ahead(&mut d, 790.0, 300.0), Some(Ahead::Take));
        assert_eq!(ahead(&mut d, 795.0, 300.0), None);
        // Out of the window: kept (the agent is asked there).
        assert_eq!(ahead(&mut d, 810.0, 300.0), None);
        let id = d.moved(false).expect("asked");
        // Back inside but near the edge: kept; well inside: let go.
        assert_eq!(ahead(&mut d, 760.0, 300.0), None);
        assert_eq!(ahead(&mut d, 700.0, 300.0), Some(Ahead::LetGo));
        // Near the edge again in the same press, after the question: not again.
        assert_eq!(ahead(&mut d, 795.0, 300.0), None);
        assert!(d.answered(id));
        // The release: nothing to let go (already).
        assert_eq!(d.button(false), None);

        // Released while taken: let go at the release.
        assert_eq!(ahead(&mut d, 400.0, 300.0), None);
        assert_eq!(d.button(true), None);
        assert_eq!(ahead(&mut d, 400.0, 10.0), Some(Ahead::Take));
        assert_eq!(d.button(false), Some(Ahead::LetGo));
        assert_eq!(d.button(false), None);

        // Scaled: the edge is wider.
        assert_eq!(d.button(true), None);
        assert_eq!(d.ahead(90.0, 300.0, 800, 600, 2.0), Some(Ahead::Take));
        assert_eq!(d.button(false), Some(Ahead::LetGo));

        // Not taken ahead (X11, Windows, an agent that does not drag out).
        d.set_take_ahead(false);
        assert_eq!(ahead(&mut d, 400.0, 300.0), None);
        assert_eq!(d.button(true), None);
        assert_eq!(ahead(&mut d, 795.0, 300.0), None);
        assert_eq!(d.button(false), None);
    }

    #[test]
    fn inside_the_window() {
        assert!(inside(0.0, 0.0, 800, 600));
        assert!(inside(799.5, 599.0, 800, 600));
        assert!(!inside(800.0, 10.0, 800, 600));
        assert!(!inside(-1.0, 10.0, 800, 600));
        assert!(!inside(10.0, 600.0, 800, 600));
    }
}
