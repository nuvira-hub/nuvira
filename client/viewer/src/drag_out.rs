//! Files dragged out of the remote picture onto this desktop (A15 b).
//!
//! The left button pressed on the picture and the pointer gone out of the window
//! with it held: the agent is asked what is dragged there (`DragOut`). It
//! answers with the files (and cancels the drag on its side), or with none; with
//! files, and the button still held, the window starts a drag of them here
//! (`nuvira_clipboard::drag::start` on Windows and macOS, `drag::Source` on
//! Linux): dropped in a folder they are copied there, their contents asked of
//! the agent as for a paste. Once per press.

/// Where a press of the left button is, for the drag out of the window.
#[derive(Default)]
pub(crate) struct DragOut {
    /// The left button is held since a press on the picture.
    left_down: bool,
    /// The question sent for this press, if any.
    asked: Option<u32>,
    next_id: u32,
    /// Linux: the drags of remote files (XDND, on their own thread).
    #[cfg(target_os = "linux")]
    pub(crate) source: nuvira_clipboard::drag::Source,
}

impl DragOut {
    /// The left button pressed (or released) on the window.
    pub(crate) fn button(&mut self, down: bool) {
        self.left_down = down;
        if down {
            self.asked = None;
        }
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
    /// the keyboard itself. macOS: the drag session takes it too; its key-up
    /// may still come to the window just after.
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
    fn inside_the_window() {
        assert!(inside(0.0, 0.0, 800, 600));
        assert!(inside(799.5, 599.0, 800, 600));
        assert!(!inside(800.0, 10.0, 800, 600));
        assert!(!inside(-1.0, 10.0, 800, 600));
        assert!(!inside(10.0, 600.0, 800, 600));
    }
}
