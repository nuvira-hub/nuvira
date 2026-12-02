//! X11: one wheel notch from a pointer without smooth scrolling counted once.
//!
//! A real wheel reaches X11 clients as XInput2 scroll valuators, with the legacy
//! buttons 4-7 marked as emulated (winit drops those). A pointer that only has the
//! buttons (XTEST: `xdotool click 5`, a remote desktop agent such as NuviraHub's own
//! or a VNC server in the viewer's session, xrdp's input driver) sends a press and
//! a release of the button per notch, unmarked, and winit 0.30 makes a
//! `MouseWheel` of each: every notch reached the remote computer twice (seen on
//! Linux Mint 22.3, Xorg 21.1, 2026-12-02).
//!
//! The raw release of such a button (a device event: winit asks for them while a
//! viewer window has the focus; on Mint they still came with Cinnamon's desktop
//! window activated) comes just before the window's event made of the same
//! release: that event is dropped. Should no raw events arrive, nothing is
//! dropped (the notch then counts twice, as before).

use std::time::{Duration, Instant};

use winit::event::MouseScrollDelta;

/// The window's event of a release follows its raw event at once (same X event);
/// a raw release with no window event after it (the pointer was over another
/// window) is forgotten after this.
const PAIRED_WITHIN: Duration = Duration::from_millis(50);

#[derive(Debug, Default)]
pub(crate) struct ButtonWheel {
    /// A raw release of buttons 4-7, not yet matched.
    released_at: Option<Instant>,
}

impl ButtonWheel {
    /// A raw (device) button event: `button` as X numbers it.
    pub fn raw_button(&mut self, button: u32, pressed: bool, now: Instant) {
        if (4..=7).contains(&button) {
            self.released_at = (!pressed).then_some(now);
        }
    }

    /// The window's wheel event: true if it is the release of a button notch whose
    /// press was already counted.
    pub fn drops(&mut self, delta: &MouseScrollDelta, now: Instant) -> bool {
        let Some(at) = self.released_at.take() else { return false };
        // winit makes ±1 line of one axis of a button 4-7.
        let from_button = matches!(*delta, MouseScrollDelta::LineDelta(x, y)
            if (x.abs() == 1.0 && y == 0.0) || (x == 0.0 && y.abs() == 1.0));
        from_button && now.saturating_duration_since(at) <= PAIRED_WITHIN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(x: f32, y: f32) -> MouseScrollDelta {
        MouseScrollDelta::LineDelta(x, y)
    }

    /// What winit gives for `xdotool click 5` (seen with `xinput test-xi2`: raw press,
    /// press, raw release, release, nothing else).
    fn xtest_notch(w: &mut ButtonWheel, button: u32, delta: MouseScrollDelta, t: Instant) -> usize {
        let mut sent = 0;
        w.raw_button(button, true, t);
        sent += usize::from(!w.drops(&delta, t));
        w.raw_button(button, false, t + Duration::from_millis(1));
        sent += usize::from(!w.drops(&delta, t + Duration::from_millis(1)));
        sent
    }

    #[test]
    fn a_button_notch_counts_once() {
        let mut w = ButtonWheel::default();
        let t = Instant::now();
        for (i, (button, delta)) in
            [(5, line(0.0, -1.0)), (4, line(0.0, 1.0)), (6, line(1.0, 0.0)), (7, line(-1.0, 0.0))]
                .into_iter()
                .enumerate()
        {
            let at = t + Duration::from_millis(600 * i as u64);
            assert_eq!(xtest_notch(&mut w, button, delta, at), 1, "button {button}");
        }
        // Fast notches, 2 ms apart.
        let sent: usize =
            (0..10).map(|i| xtest_notch(&mut w, 5, line(0.0, -1.0), t + Duration::from_millis(2 * i))).sum();
        assert_eq!(sent, 10);
    }

    #[test]
    fn a_smooth_wheel_is_untouched() {
        // A real wheel: scroll valuators only, its buttons emulated and never seen raw.
        let mut w = ButtonWheel::default();
        let t = Instant::now();
        for i in 0..20 {
            assert!(!w.drops(&line(0.0, -1.0), t + Duration::from_millis(i)));
            assert!(!w.drops(&MouseScrollDelta::PixelDelta((0.0, 3.5).into()), t));
        }
    }

    #[test]
    fn a_release_without_its_window_event_is_forgotten() {
        let mut w = ButtonWheel::default();
        let t = Instant::now();
        // Released over another window: no window event follows.
        w.raw_button(5, true, t);
        w.raw_button(5, false, t);
        // A real wheel's notch later is not dropped.
        assert!(!w.drops(&line(0.0, -1.0), t + Duration::from_millis(200)));
        // Nor the next button notch's press, even soon after.
        w.raw_button(5, false, t);
        w.raw_button(4, true, t + Duration::from_millis(5));
        assert!(!w.drops(&line(0.0, 1.0), t + Duration::from_millis(5)));
        // Other buttons do nothing.
        w.raw_button(1, false, t);
        assert!(!w.drops(&line(0.0, 1.0), t));
        // Not a button's delta: kept, and the release is used up.
        w.raw_button(5, false, t);
        assert!(!w.drops(&line(0.0, -0.4), t));
        assert!(!w.drops(&line(0.0, -1.0), t));
    }
}
