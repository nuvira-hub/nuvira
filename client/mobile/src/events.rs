//! What the Rust core tells the Swift side (the share's events here, the
//! viewer's in `view.rs`): JSON objects handed to a C callback,
//! from Tokio's threads (the Swift side moves to its own queue).

use std::ffi::{CString, c_char, c_void};

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Registered on the server: the technician can connect to `id`.
    Online { id: String },
    /// Not registered (no network, server down): tried again every 5 s.
    Offline { reason: String },
    /// A technician gave the right password: the screen is being shown.
    Connected { viewer: String, direct: bool },
    /// The session ended (`reason`: a message key starting with '@', or a text).
    Ended { reason: String },
    /// The encoder must send a keyframe now (new viewer, frame lost, asked).
    Keyframe,
    /// A chat message from the technician.
    Chat { text: String },
    /// Too many wrong passwords: no more connections until sharing starts again.
    Locked,
    /// The technician's pointer at `x`, `y` (0 to 1 across the screen sent).
    /// This and the events below only while the phone may be controlled
    /// ([`crate::share::Share::set_control`], Android).
    Pointer { x: f32, y: f32 },
    /// A mouse button (1 left, 2 right, 3 middle, as `nuvira.v1.Button`).
    Button { button: i32, down: bool },
    /// The wheel, in units of 120 per notch (positive: up, right).
    Wheel { dx: i32, dy: i32 },
    /// A key by its W3C code ("Enter", "Backspace", "Escape", "KeyA"...).
    Key { code: String, down: bool },
    /// Characters typed (viewers send them to agents with `Hello.text`).
    Text { text: String },
}

/// The C callback and its context pointer, as the Swift side gave them.
#[derive(Clone, Copy)]
pub struct Sink {
    callback: Option<extern "C" fn(*mut c_void, *const c_char)>,
    context: *mut c_void,
}

// SAFETY: the Swift side promises (nuvira_mobile.h) that the callback may be
// called from any thread with this context until the share is stopped.
unsafe impl Send for Sink {}
unsafe impl Sync for Sink {}

impl Sink {
    pub fn new(callback: Option<extern "C" fn(*mut c_void, *const c_char)>, context: *mut c_void) -> Self {
        Sink { callback, context }
    }

    /// A sink that drops everything (tests).
    pub fn none() -> Self {
        Sink { callback: None, context: std::ptr::null_mut() }
    }

    /// Hands `event` (an [`Event`] of the share, a [`crate::view::ViewEvent`] of the
    /// viewer) to the callback as JSON.
    /// Never logged: it may be typed text, the clipboard or the chat.
    pub fn send<E: Serialize>(&self, event: E) {
        let Some(callback) = self.callback else { return };
        let Ok(json) = serde_json::to_string(&event) else { return };
        // JSON never holds a NUL byte (escaped as \u0000).
        let Ok(text) = CString::new(json) else { return };
        callback(self.context, text.as_ptr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_tagged_json() {
        let json = serde_json::to_string(&Event::Online { id: "123456789".into() }).unwrap();
        assert_eq!(json, r#"{"type":"online","id":"123456789"}"#);
        assert_eq!(serde_json::to_string(&Event::Keyframe).unwrap(), r#"{"type":"keyframe"}"#);
        let json = serde_json::to_string(&Event::Connected { viewer: "PC".into(), direct: true }).unwrap();
        assert_eq!(json, r#"{"type":"connected","viewer":"PC","direct":true}"#);
        let json = serde_json::to_string(&Event::Pointer { x: 0.5, y: 0.25 }).unwrap();
        assert_eq!(json, r#"{"type":"pointer","x":0.5,"y":0.25}"#);
        let json = serde_json::to_string(&Event::Key { code: "Escape".into(), down: true }).unwrap();
        assert_eq!(json, r#"{"type":"key","code":"Escape","down":true}"#);
    }
}
