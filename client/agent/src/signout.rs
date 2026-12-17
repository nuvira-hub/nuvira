//! Windows: the person signing out, seen by the agent of their session that the
//! service started.
//!
//! At a sign-out Windows ends every process of the session, the service's agent
//! too (it runs there as SYSTEM). Ended that way it closed nothing: its viewers
//! saw the picture freeze until their 10 s timeout, then reconnected as after a
//! network loss, which a session without a token of its own (the local network
//! without the server) or let in in a way the next agent cannot repeat (the
//! temporary password and the person's confirmation) could not do: the
//! technician had to connect again by hand to reach the sign-in screen.
//!
//! Windows tells the top-level windows of the session before it ends them
//! (`WM_QUERYENDSESSION`, then `WM_ENDSESSION` with `ENDSESSION_LOGOFF`), SYSTEM
//! processes included, about half a second before. A hidden window gets them:
//! the agent then leaves as on its service's SIGTERM on Linux ([`crate::LEAVE`],
//! [`crate::ending::AGENT_RESTARTING`]): its sessions are closed with that reason,
//! the session lost is handed over to the next agent (`resume`), and it ends with
//! [`crate::ending::SIGNED_OUT_EXIT`], after which its service waits for the
//! sign-in screen's session before starting the agent there. A sign-out cancelled
//! (an app that keeps it) sends `WM_ENDSESSION` with `wParam` false: nothing then.
//! A restart or a shut-down (no `ENDSESSION_LOGOFF`) is left as it was.
//!
//! The service also stops its agent when the session to show changes (a user
//! switch, a disconnection, Remote Desktop) and when it stops itself: it then
//! signals the agent's event ([`LEAVE_EVENT`] and the process ID, created here
//! by SYSTEM with the default security: only SYSTEM can signal it) and gives it
//! a moment before ending it. The agent leaves the same way, with
//! [`crate::ending::SIGNIN_LEFT`] at the sign-in screen (someone's desktop takes
//! the console) and [`crate::ending::AGENT_RESTARTING`] otherwise. An older
//! service ends the agent at once, as before.

use std::sync::atomic::Ordering;
use std::time::Duration;

use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, ENDSESSION_LOGOFF, GetMessageW, MSG, RegisterClassW,
    TranslateMessage, WINDOW_EX_STYLE, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, w};

/// The name of the event by which the service asks its agent to leave, followed
/// by the agent's process ID (the same in nuvira-service `launch`).
pub(crate) const LEAVE_EVENT: &str = r"Global\nuvira-leave-";

/// The service's agent: waits for its service to ask it to leave (see the module
/// documentation).
pub(crate) fn on_service_request() {
    let name = HSTRING::from(format!("{LEAVE_EVENT}{}", std::process::id()));
    let event = match unsafe { CreateEventW(None, true, false, &name) } {
        Ok(event) => event,
        Err(e) => {
            warn!("the service cannot ask this agent to leave (it ends it at once): {e}");
            return;
        }
    };
    // HANDLE is not Send: it goes to the thread as a number. Never closed: it
    // lives as long as the process.
    let raw = event.0 as usize;
    let spawned = std::thread::Builder::new().name("service-leave".into()).spawn(move || {
        let event = windows::Win32::Foundation::HANDLE(raw as *mut core::ffi::c_void);
        if unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
            let key = match crate::at_signin_screen() {
                true => crate::ending::SIGNIN_LEFT,
                false => crate::ending::AGENT_RESTARTING,
            };
            info!(key, "the service stops the agent: the sessions are closed first");
            crate::LEAVE.ask(key);
        }
    });
    if let Err(e) = spawned {
        warn!("the service cannot ask this agent to leave: {e}");
    }
}

/// How long the window holds `WM_ENDSESSION` while the agent closes its
/// sessions and exits (`leave` waits up to 2 s for them); Windows ends the
/// process once the message returns.
const HOLD: Duration = Duration::from_millis(2500);

/// Starts the thread of the hidden window (the service's agent of a person's
/// session only: see the module documentation).
pub(crate) fn watch() {
    let spawned = std::thread::Builder::new().name("sign-out".into()).spawn(|| {
        if let Err(e) = run() {
            warn!("the sign-out is not seen (the viewers wait for their timeout): {e:#}");
        }
    });
    if let Err(e) = spawned {
        warn!("the sign-out is not seen: {e}");
    }
}

fn run() -> windows::core::Result<()> {
    let instance = unsafe { GetModuleHandleW(None) }?;
    let class = w!("NuviraHubSignOut");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: class,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&wc) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    // Top-level and never shown: a message-only window (HWND_MESSAGE) gets no
    // end-of-session messages.
    let _window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("NuviraHub"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }?;
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        // The agent never holds a sign-out up.
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if signing_out(wparam.0 != 0, lparam.0 as u32) {
                info!(
                    "the person signs out: the sessions are closed, the service starts the agent on the sign-in screen"
                );
                crate::LEAVE_EXIT.store(crate::ending::SIGNED_OUT_EXIT, Ordering::Relaxed);
                crate::LEAVE.ask(crate::ending::AGENT_RESTARTING);
                // The process exits from `cli` once the sessions are closed;
                // returning sooner lets Windows end it before.
                std::thread::sleep(HOLD);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// `WM_ENDSESSION` of a sign-out that goes ahead: `ending` (its `wParam`) and
/// `ENDSESSION_LOGOFF` among its flags (`lParam`); not a restart or a shut-down,
/// nor a sign-out cancelled.
fn signing_out(ending: bool, flags: u32) -> bool {
    ending && flags & ENDSESSION_LOGOFF != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_sign_out_that_goes_ahead() {
        // As seen on Windows 10 at a sign-out from the Start menu.
        assert!(signing_out(true, 0x8000_0000));
        assert!(signing_out(true, 0x8000_0000 | 0x1), "with ENDSESSION_CLOSEAPP too");
        assert!(!signing_out(false, 0x8000_0000), "cancelled");
        assert!(!signing_out(true, 0), "a restart or a shut-down");
    }
}
