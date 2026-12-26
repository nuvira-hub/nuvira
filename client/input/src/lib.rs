//! Injection of the input received from the viewer.
//!
//! - Windows: SendInput (`windows.rs`). The secure desktop (UAC, sign-in) needs
//!   the system service (nuvira-service).
//! - macOS: CGEvent; Linux: RemoteDesktop portal / XTest (phase 4).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nuvira_proto::v1::InputEvent;

pub mod keys;
pub mod privacy;
#[cfg(target_os = "linux")]
#[path = "local_input_linux.rs"]
pub mod local_input;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod keymap_wayland;
#[cfg(target_os = "linux")]
mod ibus_watch;
#[cfg(target_os = "macos")]
pub mod macos;
/// Keys typed into the macOS lock screen by a virtual HID keyboard.
#[cfg(target_os = "macos")]
#[path = "lockhid_mac.rs"]
pub mod lockhid;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(windows)]
mod windows;

/// Area of the transmitted screen in the virtual desktop, in physical pixels.
#[derive(Debug, Clone, Copy)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

pub trait InputInjector: Send {
    fn inject(&mut self, event: &InputEvent) -> anyhow::Result<()>;

    /// Releases keys and buttons still pressed (end of session, lost connection).
    fn release_all(&mut self);

    /// The transmitted screen changed: mouse coordinates refer to this one.
    fn set_screen(&mut self, screen: ScreenRect);

    /// `button`, pressed by this injector, was let go by someone else (the
    /// drag probe released it over its own window, A15 b): no longer held, so
    /// that the viewer's release, when it comes, is left out like any release
    /// of a button not pressed here.
    fn forget_button(&mut self, _button: nuvira_proto::v1::Button) {}

    /// Once `stop` is set, a text being typed ends at the next character.
    fn stop_with(&mut self, _stop: Arc<AtomicBool>) {}
}

/// Most characters typed from one [`nuvira_proto::v1::Text`]: a longer one is cut.
pub const MAX_TEXT_CHARS: usize = 10_000;

/// A piece of a [`nuvira_proto::v1::Text`]: a character to type as it is, or the
/// key of one of its control characters (W3C code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    Char(char),
    Key(&'static str),
}

/// The pieces of a text: "\n" or "\r\n" is Enter, "\t" Tab, "\u{8}" Backspace;
/// other control characters are left out.
pub fn pieces(text: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut chars = text.chars().take(MAX_TEXT_CHARS).peekable();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\r' => {
                chars.next_if_eq(&'\n');
                Piece::Key("Enter")
            }
            '\n' => Piece::Key("Enter"),
            '\t' => Piece::Key("Tab"),
            '\u{8}' => Piece::Key("Backspace"),
            c if c.is_control() => continue,
            c => Piece::Char(c),
        });
    }
    out
}

/// The [`pieces`] of a text, as long as `stop` is not set: control taken away
/// from the viewer ends a long text where it is.
pub fn pieces_until(text: &str, stop: &Arc<AtomicBool>) -> impl Iterator<Item = Piece> + use<> {
    let stop = stop.clone();
    pieces(text).into_iter().take_while(move |_| !stop.load(Ordering::Relaxed))
}

/// Furthest the wheel turns in one event: 50 notches, more than any hand does.
/// On X11 each notch is a click of its own, and one event could ask for millions.
const MAX_WHEEL: i32 = 50 * 120;

/// Whether an event may reach the system: a mouse move whose coordinate is not
/// a finite number (NaN, infinity) points nowhere and is dropped (VWR-7; Windows
/// and X11 turned NaN into the screen's top-left corner, Wayland and macOS passed
/// it on). The viewers never send one; a misbehaving one could.
pub fn injectable(event: &InputEvent) -> bool {
    match &event.event {
        Some(nuvira_proto::v1::input_event::Event::MouseMove(m)) => m.x.is_finite() && m.y.is_finite(),
        _ => true,
    }
}

/// The system's injector behind the [`injectable`] check.
struct Checked(Box<dyn InputInjector>);

impl InputInjector for Checked {
    fn inject(&mut self, event: &InputEvent) -> anyhow::Result<()> {
        if !injectable(event) {
            tracing::debug!("mouse move to a non-finite position dropped");
            return Ok(());
        }
        if let Some(nuvira_proto::v1::input_event::Event::MouseWheel(w)) = &event.event {
            let (dx, dy) = (w.dx.clamp(-MAX_WHEEL, MAX_WHEEL), w.dy.clamp(-MAX_WHEEL, MAX_WHEEL));
            let wheel = nuvira_proto::v1::MouseWheel { dx, dy };
            return self.0.inject(&InputEvent {
                event: Some(nuvira_proto::v1::input_event::Event::MouseWheel(wheel)),
            });
        }
        self.0.inject(event)
    }

    fn release_all(&mut self) {
        self.0.release_all();
    }

    fn set_screen(&mut self, screen: ScreenRect) {
        self.0.set_screen(screen);
    }

    fn forget_button(&mut self, button: nuvira_proto::v1::Button) {
        self.0.forget_button(button);
    }

    fn stop_with(&mut self, stop: Arc<AtomicBool>) {
        self.0.stop_with(stop);
    }
}

/// Opens input injection on the given screen.
pub fn open(screen: ScreenRect) -> anyhow::Result<Box<dyn InputInjector>> {
    Ok(Box::new(Checked(open_system(screen)?)))
}

fn open_system(screen: ScreenRect) -> anyhow::Result<Box<dyn InputInjector>> {
    #[cfg(windows)]
    return Ok(Box::new(windows::SendInputInjector::new(screen)));
    #[cfg(target_os = "linux")]
    {
        if wayland_session() {
            // One screen of the session, or all of them.
            let mut injector = linux::PortalInjector::new()?;
            injector.set_screen(screen);
            Ok(Box::new(injector))
        } else {
            // One monitor of the X screen, or all of it.
            let mut injector = x11::XTestInjector::new()?;
            injector.set_screen(screen);
            Ok(Box::new(injector))
        }
    }
    #[cfg(target_os = "macos")]
    return Ok(Box::new(macos::QuartzInjector::new(screen)?));
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = screen;
        anyhow::bail!("remote input control is not available on this system yet");
    }
}

/// Windows: turns on a display that power saving turned off (an injected
/// one-pixel move and back, which privacy mode lets through). Call it from a
/// thread on the input desktop.
#[cfg(windows)]
pub fn wake_display() {
    windows::wake_display();
}

/// Whether Ctrl+Alt+Del (SecureAttention) can be done from here: on Windows only
/// with nuvira-service running and this agent started by it; elsewhere it is not
/// a Windows key at all (the viewer offers it only towards Windows).
pub fn secure_attention_available() -> bool {
    #[cfg(windows)]
    {
        windows::secure_attention_available()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// How a saved credential (S6) is typed on Windows: each character as a
/// `VK_PACKET` (`KEYEVENTF_UNICODE`, independent of the keyboard layout), or as
/// the keys of the foreground window's layout (for a screen that ignores
/// `VK_PACKET`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretTyping {
    Unicode,
    Keys,
}

/// Windows: types a secret (see [`SecretTyping`]), one UTF-16 unit every `pace`,
/// stopping as soon as `keep_going` says no. Call it from a thread on the input
/// desktop. Nothing of `units` is logged or kept.
#[cfg(windows)]
pub fn type_secret(
    units: &[u16],
    mode: SecretTyping,
    pace: std::time::Duration,
    keep_going: &mut dyn FnMut() -> bool,
) -> Result<(), String> {
    windows::type_secret(units, mode, pace, keep_going)
}

/// Windows: presses and releases one key by its W3C code (`Tab`, `Enter`).
#[cfg(windows)]
pub fn press_key(code: &str) -> Result<(), String> {
    windows::press_key(code)
}

/// Makes the process per-monitor DPI aware: coordinates in physical pixels,
/// consistent with the capture ones. Call it at start-up, before creating windows.
pub fn set_dpi_awareness() {
    #[cfg(windows)]
    windows::set_dpi_awareness();
}

/// A Wayland session (input through the portal); otherwise X11.
#[cfg(target_os = "linux")]
pub(crate) fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[cfg(test)]
mod tests {
    use super::{Checked, InputInjector, MAX_WHEEL, Piece, ScreenRect, injectable, pieces, pieces_until};
    use nuvira_proto::v1::input_event::Event;
    use nuvira_proto::v1::{InputEvent, Key, MouseMove, MouseWheel};

    fn mv(x: f32, y: f32) -> InputEvent {
        InputEvent { event: Some(Event::MouseMove(MouseMove { x, y })) }
    }

    #[test]
    fn non_finite_moves_are_not_injectable() {
        for (x, y) in [(f32::NAN, 0.5), (0.5, f32::NAN), (f32::INFINITY, 0.5), (0.5, f32::NEG_INFINITY)] {
            assert!(!injectable(&mv(x, y)), "({x}, {y})");
        }
        // Out of range but finite: the injectors clamp it to the edge, as before.
        for (x, y) in [(0.0, 0.0), (1.0, 1.0), (0.5, 0.25), (-0.5, 2.0), (f32::MAX, f32::MIN)] {
            assert!(injectable(&mv(x, y)), "({x}, {y})");
        }
        let key = InputEvent { event: Some(Event::Key(Key { code: "KeyA".into(), down: true })) };
        assert!(injectable(&key));
        assert!(injectable(&InputEvent { event: None }));
    }

    #[test]
    fn checked_injector_drops_only_non_finite_moves() {
        #[derive(Default)]
        struct Seen(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl InputInjector for Seen {
            fn inject(&mut self, event: &InputEvent) -> anyhow::Result<()> {
                self.0.lock().unwrap().push(format!("{:?}", event.event));
                Ok(())
            }
            fn release_all(&mut self) {
                self.0.lock().unwrap().push("release_all".into());
            }
            fn set_screen(&mut self, screen: ScreenRect) {
                self.0.lock().unwrap().push(format!("screen {}", screen.width));
            }
            fn forget_button(&mut self, button: nuvira_proto::v1::Button) {
                self.0.lock().unwrap().push(format!("forget {button:?}"));
            }
        }
        let seen = Seen::default();
        let log = seen.0.clone();
        let mut checked = Checked(Box::new(seen));
        checked.inject(&mv(f32::NAN, f32::NAN)).unwrap();
        checked.inject(&mv(0.25, f32::INFINITY)).unwrap();
        checked.inject(&mv(0.25, 0.75)).unwrap();
        checked.set_screen(ScreenRect { left: 0, top: 0, width: 640, height: 480 });
        checked.release_all();
        checked.forget_button(nuvira_proto::v1::Button::Left);
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 4, "{log:?}");
        assert!(log[0].contains("x: 0.25, y: 0.75"), "{log:?}");
        assert_eq!(log[1..], ["screen 640".to_string(), "release_all".to_string(), "forget Left".to_string()]);
    }

    #[test]
    fn a_wheel_event_turns_a_bounded_distance() {
        struct Seen(std::sync::Arc<std::sync::Mutex<Vec<(i32, i32)>>>);
        impl InputInjector for Seen {
            fn inject(&mut self, event: &InputEvent) -> anyhow::Result<()> {
                if let Some(Event::MouseWheel(w)) = &event.event {
                    self.0.lock().unwrap().push((w.dx, w.dy));
                }
                Ok(())
            }
            fn release_all(&mut self) {}
            fn set_screen(&mut self, _: ScreenRect) {}
        }
        let seen = std::sync::Arc::default();
        let mut checked = Checked(Box::new(Seen(std::sync::Arc::clone(&seen))));
        for (dx, dy) in [(0, -120), (i32::MIN, i32::MAX)] {
            checked.inject(&InputEvent { event: Some(Event::MouseWheel(MouseWheel { dx, dy })) }).unwrap();
        }
        assert_eq!(*seen.lock().unwrap(), [(0, -120), (-MAX_WHEEL, MAX_WHEEL)]);
    }

    #[test]
    fn a_stopped_text_ends_at_the_next_piece() {
        let stop = std::sync::Arc::default();
        let mut text = pieces_until("abc", &stop);
        assert_eq!(text.next(), Some(Piece::Char('a')));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(text.next(), None);
    }

    #[test]
    fn text_pieces() {
        assert_eq!(
            pieces("è€\r\nA\t\u{8}\u{7}\n😀"),
            [
                Piece::Char('è'),
                Piece::Char('€'),
                Piece::Key("Enter"),
                Piece::Char('A'),
                Piece::Key("Tab"),
                Piece::Key("Backspace"),
                Piece::Key("Enter"),
                Piece::Char('😀'),
            ]
        );
    }
}
