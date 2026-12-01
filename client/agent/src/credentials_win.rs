//! Saved credentials on Windows (S6): the thread moved to the input desktop, UI
//! Automation for the focused element, SendInput for the keys.

use std::time::Duration;

use tracing::info;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, UIA_EditControlTypeId};

use crate::credentials::{Desk, FAILED, Focused, UNSUPPORTED};

/// The input desktop as seen from this thread (which must be a new one: a thread
/// that already has windows or COM cannot change desktop).
pub(crate) struct WinDesk {
    automation: IUIAutomation,
    mode: nuvira_input::SecretTyping,
    pace: Duration,
    /// Dropped after `automation` (fields drop in order).
    _com: Com,
}

/// COM initialised on this thread, uninitialised when dropped.
struct Com;

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: balances the CoInitializeEx of `WinDesk::open` on this thread.
        unsafe { CoUninitialize() };
    }
}

impl WinDesk {
    /// Moves this thread to the input desktop (`Winlogon` for the UAC prompt, the
    /// lock and the sign-in screens: only SYSTEM can) and opens UI Automation on it.
    pub(crate) fn open(mode: nuvira_input::SecretTyping, pace: Duration) -> Result<Self, String> {
        if let Some(name) = nuvira_capture::desktop::follow_input_desktop() {
            info!("saved credential: on desktop {name}");
        }
        // The thread could not get there (not SYSTEM on the secure desktop).
        let input = nuvira_capture::desktop::input_desktop_name();
        if input.is_none() || input != nuvira_capture::desktop::thread_desktop_name() {
            return Err(UNSUPPORTED.into());
        }
        // SAFETY: COM on this thread, for its lifetime (uninitialised in Drop).
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| format!("{FAILED}: COM: {e}"))?;
        let com = Com;
        // SAFETY: an in-process COM object created on this thread.
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("{FAILED}: UI Automation: {e}"))?;
        Ok(WinDesk { automation, mode, pace, _com: com })
    }
}

impl Desk for WinDesk {
    fn desktop(&self) -> Option<String> {
        nuvira_capture::desktop::input_desktop_name()
    }

    fn focused(&self) -> Focused {
        // SAFETY: UI Automation calls on the thread that created it.
        let element = match unsafe { self.automation.GetFocusedElement() } {
            Ok(e) => e,
            Err(_) => return Focused::Unknown,
        };
        let password = unsafe { element.CurrentIsPassword() }.map(|b| b.as_bool());
        let control = unsafe { element.CurrentControlType() };
        match (password, control) {
            (Ok(true), _) => Focused::Password,
            (Ok(false), Ok(c)) if c == UIA_EditControlTypeId => Focused::Edit,
            (Err(_), Err(_)) => Focused::Unknown,
            _ => Focused::Other,
        }
    }

    fn type_units(&self, units: &[u16], keep_going: &mut dyn FnMut() -> bool) -> Result<(), String> {
        nuvira_input::type_secret(units, self.mode, self.pace, keep_going)
    }

    fn press(&self, code: &str) -> Result<(), String> {
        nuvira_input::press_key(code)
    }

    fn settle(&self) {
        std::thread::sleep(crate::credentials::AFTER_TAB);
    }
}
