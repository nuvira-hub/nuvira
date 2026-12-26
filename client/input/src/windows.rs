//! Input injection with SendInput.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use nuvira_proto::v1::{Button, InputEvent, input_event::Event};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_NUMLOCK, VK_PAUSE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayout, HKL, MAPVK_VK_TO_VSC, MapVirtualKeyExW, VK_CAPITAL, VK_CONTROL, VK_MENU,
    VK_SHIFT, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
};
use windows::core::HSTRING;

use crate::privacy::INJECTED_TAG;
use crate::{InputInjector, Piece, ScreenRect, keys};

pub fn set_dpi_awareness() {
    if let Err(e) = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) } {
        // Already set (e.g. by the manifest) or system too old.
        debug!("SetProcessDpiAwarenessContext: {e}");
    }
}

/// Pressed key, to be released at the end of the session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Held {
    Key(String),
    Button(i32),
}

pub struct SendInputInjector {
    screen: ScreenRect,
    held: HashSet<Held>,
    /// Ends a text being typed (`InputInjector::stop_with`).
    stop: Arc<AtomicBool>,
}

impl SendInputInjector {
    pub fn new(screen: ScreenRect) -> Self {
        Self { screen, held: HashSet::new(), stop: Arc::default() }
    }

    fn mouse(&self, flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) {
        send(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: INJECTED_TAG },
            },
        });
    }

    fn move_to(&self, x: f32, y: f32) {
        let s = self.screen;
        let px = s.left as f64 + (x.clamp(0.0, 1.0) as f64) * (s.width.saturating_sub(1)) as f64;
        let py = s.top as f64 + (y.clamp(0.0, 1.0) as f64) * (s.height.saturating_sub(1)) as f64;
        // Absolute coordinates normalised to 0..65535 over the whole virtual desktop.
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            )
        };
        let ax = ((px - vx as f64) * 65535.0 / (vw - 1).max(1) as f64).round() as i32;
        let ay = ((py - vy as f64) * 65535.0 / (vh - 1).max(1) as f64).round() as i32;
        self.mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, ax, ay, 0);
    }

    fn button(&mut self, button: Button, down: bool) {
        let (flags, data) = match (button, down) {
            (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (Button::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1 as i32),
            (Button::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1 as i32),
            (Button::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2 as i32),
            (Button::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2 as i32),
            (Button::Unspecified, _) => return,
        };
        // A release of a button this injector did not press is left out: it
        // would let go of a button held at this computer.
        if !self.track(Held::Button(button as i32), down) && !down {
            return;
        }
        self.mouse(flags, 0, 0, data);
    }

    fn key(&mut self, code: &str, down: bool) {
        let up = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
        let input = if let Some(sc) = keys::scan_code(code) {
            let ext = if sc.extended { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
            keyboard(VIRTUAL_KEY(0), sc.code, KEYEVENTF_SCANCODE | ext | up)
        } else {
            // Keys without a simple scan code: the virtual key is used.
            let vk = match code {
                "Pause" => VK_PAUSE,
                "NumLock" => VK_NUMLOCK,
                _ => {
                    warn!(code, "unknown key ignored");
                    return;
                }
            };
            let ext = if vk == VK_NUMLOCK { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
            keyboard(vk, 0, ext | up)
        };
        // A release of a key this injector did not press is left out (as on
        // X11 and Wayland): it would let go of a key held at this computer.
        if !self.track(Held::Key(code.to_string()), down) && !down {
            return;
        }
        send(input);
    }

    /// Characters as they are (`KEYEVENTF_UNICODE`: Windows gives the window a
    /// VK_PACKET, whatever the layout); control characters as their keys.
    fn text(&mut self, text: &str) {
        for piece in crate::pieces_until(text, &self.stop) {
            match piece {
                Piece::Key(code) => {
                    self.key(code, true);
                    self.key(code, false);
                }
                Piece::Char(c) => {
                    let mut units = [0u16; 2];
                    for &unit in c.encode_utf16(&mut units).iter() {
                        send(keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE));
                        send(keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                    }
                }
            }
        }
    }

    /// Records a press or release; whether the state changed (a release of
    /// something not held does not change it).
    fn track(&mut self, held: Held, down: bool) -> bool {
        if down { self.held.insert(held) } else { self.held.remove(&held) }
    }
}

fn keyboard(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: INJECTED_TAG },
        },
    }
}

/// Event created by nuvira-service: signalling it asks the service for Ctrl+Alt+Del.
/// With the default security of an object created by SYSTEM, only SYSTEM can signal it.
/// The same name is in nuvira-service (`scm.rs`).
const SAS_EVENT: &str = r"Global\nuvira-sas";

/// Ctrl+Alt+Del. Windows accepts it only from a service (`SendSAS`, with the
/// SoftwareSASGeneration policy set by `nuvira-service install`): the agent asks
/// the service for it. Without the service it is not available.
fn secure_attention() {
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(SAS_EVENT)) };
    match event {
        Ok(event) => {
            info!("Ctrl+Alt+Del requested by the viewer");
            let _ = unsafe { SetEvent(event) };
            let _ = unsafe { CloseHandle(event) };
        }
        Err(e) => warn!("Ctrl+Alt+Del not available: nuvira-service is needed ({e})"),
    }
}

/// Whether [`secure_attention`] can work: this process may signal the service's
/// event (the service is running and this agent was started by it, as SYSTEM).
pub(crate) fn secure_attention_available() -> bool {
    match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(SAS_EVENT)) } {
        Ok(event) => {
            let _ = unsafe { CloseHandle(event) };
            true
        }
        Err(_) => false,
    }
}

fn send(input: INPUT) {
    let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    if sent == 0 {
        // Happens when the foreground window has higher privileges (UIPI) or on the secure desktop.
        debug!("SendInput refused: {}", windows::core::Error::from_thread());
    }
}

/// Turns on a display that power saving turned off: a one-pixel relative move
/// and back (no net movement), which Windows counts as user input. Tagged like the
/// rest of the injected input, so privacy mode's hook lets it through. The calling
/// thread must be on the input desktop (the lock screen is `Winlogon`).
pub fn wake_display() {
    let step = |dx: i32| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy: 0, mouseData: 0, dwFlags: MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: INJECTED_TAG },
        },
    };
    let inputs = [step(1), step(-1)];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        debug!("display wake-up refused: {}", windows::core::Error::from_thread());
    }
}

/// Types a secret (a saved credential, S6) as UTF-16 units, one every `pace`,
/// asking `keep_going` before each: it stops (with an error) as soon as that
/// says no. `Unicode` sends each unit as a `VK_PACKET` (`KEYEVENTF_UNICODE`,
/// any layout); `Keys` presses the key of each character in the keyboard layout
/// of the foreground window, with Shift, Ctrl and Alt as that layout wants
/// (for screens that ignore `VK_PACKET`), and falls back to `VK_PACKET` for
/// characters the layout has no key for. Nothing is logged of the units, and no
/// copy of them is kept.
pub fn type_secret(
    units: &[u16],
    mode: crate::SecretTyping,
    pace: std::time::Duration,
    keep_going: &mut dyn FnMut() -> bool,
) -> Result<(), String> {
    let layout = foreground_layout();
    for &unit in units {
        if !keep_going() {
            return Err("stopped".into());
        }
        let inputs = match mode {
            crate::SecretTyping::Keys => layout_keys(unit, layout).unwrap_or_else(|| unicode_unit(unit)),
            crate::SecretTyping::Unicode => unicode_unit(unit),
        };
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            return Err(format!("SendInput refused: {}", windows::core::Error::from_thread()));
        }
        std::thread::sleep(pace);
    }
    Ok(())
}

/// Presses and releases a key by its W3C code (`Tab`, `Enter`), by scan code.
pub fn press_key(code: &str) -> Result<(), String> {
    let sc = keys::scan_code(code).ok_or_else(|| format!("unknown key {code}"))?;
    let ext = if sc.extended { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
    let inputs = [
        keyboard(VIRTUAL_KEY(0), sc.code, KEYEVENTF_SCANCODE | ext),
        keyboard(VIRTUAL_KEY(0), sc.code, KEYEVENTF_SCANCODE | ext | KEYEVENTF_KEYUP),
    ];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(format!("SendInput refused: {}", windows::core::Error::from_thread()));
    }
    Ok(())
}

/// One UTF-16 unit as a `VK_PACKET`, pressed and released.
fn unicode_unit(unit: u16) -> Vec<INPUT> {
    vec![
        keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE),
        keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
    ]
}

/// The keyboard layout of the foreground window's thread (the one that gets
/// the keys), else this thread's.
fn foreground_layout() -> HKL {
    unsafe {
        let window = GetForegroundWindow();
        let thread = if window.0.is_null() { 0 } else { GetWindowThreadProcessId(window, None) };
        GetKeyboardLayout(thread)
    }
}

/// The keys that type `unit` in `layout`: the modifiers it needs, the key, then
/// the modifiers released (by scan code, so that the screen sees real keys).
/// `None` when the layout has no key for it.
fn layout_keys(unit: u16, layout: HKL) -> Option<Vec<INPUT>> {
    let found = unsafe { VkKeyScanExW(unit, layout) };
    if found == -1 {
        return None;
    }
    let vk = (found as u16) & 0xff;
    let mut shift = ((found as u16) >> 8) & 0xff;
    // Other states (Hankaku, the layout's own) are not pressed: Unicode instead.
    if shift & !0x07 != 0 {
        return None;
    }
    // Caps Lock on turns letters to capitals: Shift the other way round.
    let caps = unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1 != 0;
    if caps && (u16::from(b'A')..=u16::from(b'Z')).contains(&vk) {
        shift ^= 1;
    }
    let scan = |vk: u16| unsafe { MapVirtualKeyExW(u32::from(vk), MAPVK_VK_TO_VSC, Some(layout)) } as u16;
    let key = |vk: u16, up: bool| {
        let up = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
        match scan(vk) {
            0 => keyboard(VIRTUAL_KEY(vk), 0, up),
            code => keyboard(VIRTUAL_KEY(0), code, KEYEVENTF_SCANCODE | up),
        }
    };
    let modifiers: Vec<u16> = [(1, VK_SHIFT), (2, VK_CONTROL), (4, VK_MENU)]
        .into_iter()
        .filter(|(bit, _)| shift & bit != 0)
        .map(|(_, vk)| vk.0)
        .collect();
    let mut inputs: Vec<INPUT> = modifiers.iter().map(|&m| key(m, false)).collect();
    inputs.push(key(vk, false));
    inputs.push(key(vk, true));
    inputs.extend(modifiers.iter().rev().map(|&m| key(m, true)));
    Some(inputs)
}

impl InputInjector for SendInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        match &event.event {
            Some(Event::MouseMove(m)) => self.move_to(m.x, m.y),
            Some(Event::MouseButton(b)) => self.button(b.button(), b.down),
            Some(Event::MouseWheel(w)) => {
                if w.dy != 0 {
                    self.mouse(MOUSEEVENTF_WHEEL, 0, 0, w.dy);
                }
                if w.dx != 0 {
                    self.mouse(MOUSEEVENTF_HWHEEL, 0, 0, w.dx);
                }
            }
            Some(Event::Key(k)) => self.key(&k.code, k.down),
            Some(Event::SecureAttention(_)) => secure_attention(),
            Some(Event::Text(t)) => self.text(&t.text),
            None => {}
        }
        Ok(())
    }

    fn set_screen(&mut self, screen: ScreenRect) {
        self.screen = screen;
    }

    fn stop_with(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }

    fn release_all(&mut self) {
        // Released while still recorded as held, so that each release is sent.
        let held: Vec<Held> = self.held.iter().cloned().collect();
        for held in held {
            match held {
                Held::Key(code) => self.key(&code, false),
                Held::Button(b) => self.button(Button::try_from(b).unwrap_or_default(), false),
            }
        }
        self.held.clear();
    }

    fn forget_button(&mut self, button: Button) {
        self.held.remove(&Held::Button(button as i32));
    }
}

impl Drop for SendInputInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod forget_tests {
    use super::*;

    /// A button let go by someone else is no longer held: the viewer's release
    /// of it is then left out (and nothing is released at the session's end).
    #[test]
    fn a_forgotten_button_is_not_released_again() {
        let mut injector = SendInputInjector::new(ScreenRect { left: 0, top: 0, width: 640, height: 480 });
        assert!(injector.track(Held::Button(Button::Left as i32), true));
        injector.forget_button(Button::Left);
        assert!(injector.held.is_empty());
        // The release that follows changes nothing, so `button` sends nothing.
        assert!(!injector.track(Held::Button(Button::Left as i32), false));
        // Forgetting a button not held is harmless; a new press is tracked again.
        injector.forget_button(Button::Right);
        assert!(injector.track(Held::Button(Button::Left as i32), true));
        injector.held.clear();
    }
}
