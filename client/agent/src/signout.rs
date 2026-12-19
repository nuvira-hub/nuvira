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
//! A restart or a shut-down (no `ENDSESSION_LOGOFF`) closes the sessions with the
//! same reason, so the viewers wait for the computer to come back (up to their
//! 2 minutes) instead of taking the network-loss path ("connection lost" after
//! 10 s of frozen picture); nothing is handed over to the agent after the restart
//! ([`crate::SHUTTING_DOWN`]): the viewer is let in again by its password.
//!
//! The service also stops its agent when the session to show changes (a user
//! switch, a disconnection, Remote Desktop) and when it stops itself: it then
//! signals the agent's event ([`LEAVE_EVENT`] and the process ID, created here
//! by SYSTEM with the default security: only SYSTEM can signal it) and gives it
//! a moment before ending it. The agent leaves the same way, with
//! [`crate::ending::SIGNIN_LEFT`] at the sign-in screen (someone's desktop takes
//! the console) and [`crate::ending::AGENT_RESTARTING`] otherwise. An older
//! service ends the agent at once, as before.
//!
//! The sign-in screen's agent does not wait for its service when its session
//! leaves the console (a switch back to a session already open): Windows ends
//! that session's processes less than a second later, and the service sees the
//! change only at its next look (twice a second, after the moment without any
//! console session). Ended before its close went out, its viewers froze until
//! their 10 s timeout (2 of 6 switches back on a domain PC, 2026-12-18). The
//! hidden window gets `WTS_CONSOLE_DISCONNECT` for its own session at once: the
//! agent then leaves with [`crate::ending::SIGNIN_LEFT`] and
//! [`crate::ending::SIGNIN_GONE_EXIT`], and its service starts the agent in the
//! session that has the console.
//!
//! When the session to show changes (a user switch) or someone signs in to the
//! sign-in screen's own session, the service starts the next agent first and
//! tells this one ([`SUCCESSOR_EVENT`]): it keeps its viewers, but once the next
//! agent has taken its place on the server it does not register again. The next
//! agent says it is ready ([`READY_EVENT`]: registered, and its encoder started
//! once, see [`registered`]); then the service asks this one to leave, and its
//! viewers connect again at once to an agent that is ready: the picture stops
//! for about the time they take to connect, instead of the next agent's whole
//! start.

use std::sync::atomic::Ordering;
use std::time::Duration;

use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, ENDSESSION_LOGOFF, GetMessageW, MSG, RegisterClassW,
    TranslateMessage, WINDOW_EX_STYLE, WM_ENDSESSION, WM_QUERYENDSESSION, WM_WTSSESSION_CHANGE, WNDCLASSW,
    WS_OVERLAPPED, WTS_CONSOLE_DISCONNECT,
};
use windows::core::{HSTRING, w};

/// The name of the event by which the service asks its agent to leave, followed
/// by the agent's process ID (the same in nuvira-service `launch`).
pub(crate) const LEAVE_EVENT: &str = r"Global\nuvira-leave-";

/// The event by which the service tells its agent that the next one is
/// starting, followed by the agent's process ID (nuvira-service `launch`).
const SUCCESSOR_EVENT: &str = r"Global\nuvira-successor-";

/// The event the agent sets once registered on its server, followed by its
/// process ID (nuvira-service `launch`).
const READY_EVENT: &str = r"Global\nuvira-ready-";

/// Creates the event `prefix` + this process's ID (manual reset, not set; by
/// SYSTEM with the default security: only SYSTEM can open it). Never closed: it
/// lives as long as the process. As a number: HANDLE is not Send.
fn own_event(prefix: &str) -> windows::core::Result<usize> {
    let name = HSTRING::from(format!("{prefix}{}", std::process::id()));
    unsafe { CreateEventW(None, true, false, &name) }.map(|e| e.0 as usize)
}

/// Waits on a thread for the event made by [`own_event`], then runs `then`.
fn on_event(prefix: &'static str, thread: &str, then: impl FnOnce() + Send + 'static) {
    let raw = match own_event(prefix) {
        Ok(raw) => raw,
        Err(e) => {
            warn!("{prefix}: {e}");
            return;
        }
    };
    let spawned = std::thread::Builder::new().name(thread.into()).spawn(move || {
        let event = windows::Win32::Foundation::HANDLE(raw as *mut core::ffi::c_void);
        if unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
            then();
        }
    });
    if let Err(e) = spawned {
        warn!("{prefix}: {e}");
    }
}

/// Registered on the server: the service may let the previous agent go (see the
/// module documentation) once this one can also show the screen quickly. Once
/// per process.
///
/// Said at once after registering (before the background encoder test, 1e53f11)
/// the previous agent left 0.2-0.4 s after the PIN, and this one then took 3-5 s
/// in Windows' welcome phase to start its first session, the Media Foundation
/// encoder alone 2-3.2 s: the picture stood still 5-7 s instead of 1.4-3.2 s
/// (Lenovo W11, 2026-12-18). Now a service's agent first has the encoder plan
/// (kept from before: at once) and has started that encoder once
/// ([`nuvira_codec::warm_up_encoder`]), at most [`READY_WARM_MAX`] after
/// registering, which is well inside the service's wait. Registering itself
/// stays early: a viewer waiting after a restart of the service or at boot
/// (nobody to take over from) connects as soon as it is there.
pub(crate) fn registered(config: &crate::AgentConfig, warm: bool) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let (plan, settings) = (config.plan, config.encoder_settings());
        let warm = warm && config.synthetic.is_none();
        let spawned = std::thread::Builder::new().name("ready".into()).spawn(move || {
            if warm {
                warm_up(plan, settings, std::time::Instant::now() + READY_WARM_MAX);
            }
            set_ready();
        });
        if let Err(e) = spawned {
            warn!("ready: {e}");
            set_ready();
        }
    });
}

/// The longest a service's agent waits for its encoder before saying it is
/// ready (the service waits up to 15 s, `TAKE_OVER_WAIT`).
const READY_WARM_MAX: Duration = Duration::from_secs(6);

/// How long the encoder started by [`warm_up`] is kept, so that what it loaded
/// stays loaded for the first session.
const WARM_KEEP: Duration = Duration::from_secs(30);

/// The encoder plan, then that encoder started once, until `deadline`.
fn warm_up(
    chosen: nuvira_codec::EncoderPlan,
    settings: nuvira_codec::EncoderSettings,
    deadline: std::time::Instant,
) {
    let start = std::time::Instant::now();
    let Some(plan) = crate::encoder_plan::plan_by(chosen, deadline) else {
        info!("the encoder test did not end in time: ready without it");
        return;
    };
    // A session waited for the test (no result kept from before): it starts its
    // own encoder now, and a warm-up's at the same moment would never be used.
    if crate::encoder_plan::a_session_waited() {
        info!(?plan, "a session waited for the encoder test and starts its own encoder: no warm-up");
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("encoder warm-up".into()).spawn(move || {
        // With GPU input, on the device the first session's capture then takes
        // (`nuvira_capture::warm_device`): the session takes over the warm-up's
        // whole hardware session, its device manager set already. Given only an
        // MFT activated, setting the capture's device on it took 0.50-1.22 s at
        // the Lenovo's sign-ins (Quick Sync, 2026-12-18), the picture frozen
        // 2.1-5.1 s. Made within the warm-up: a session's encoder starting
        // meanwhile waits for it, and a session's capture waits for the device
        // (PC-RTX 2026-12-19: one started while it was being made, ~285 ms,
        // made its own, and its encoder let the warm-up's session go).
        let make_device = || match nuvira_capture::warm_device() {
            Ok(device) => Some(nuvira_codec::GpuDevice(device)),
            Err(e) => {
                info!("no device made beforehand for the capture: {e:#}");
                None
            }
        };
        let encoder = nuvira_codec::warm_up_encoder(plan, settings, make_device);
        let _ = tx.send(encoder.as_ref().map(|_| ()).map_err(|e| format!("{e:#}")));
        if let Ok(mut encoder) = encoder {
            // Kept for the first session's encoder to take over, after "ready"
            // (not before: with GPU input that takes 0.1-0.2 s more, and the
            // service lets the previous agent go only after "ready"). A
            // session's encoder that starts in between waits for it
            // (`nuvira_codec::WarmEncoder::hand_over`), instead of opening its own
            // (PC-RTX 2026-12-18: 32 ms after "ready", 121 ms from scratch).
            encoder.hand_over();
            std::thread::sleep(WARM_KEEP);
            drop(encoder);
        }
        // Not taken by a capture meanwhile: let go.
        if nuvira_capture::release_warm_device() {
            info!("the device made for the capture was not taken: let go");
        }
    });
    if let Err(e) = spawned {
        warn!("encoder warm-up: {e}");
        return;
    }
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    let took_ms = |s: std::time::Instant| s.elapsed().as_millis() as u64;
    match rx.recv_timeout(left) {
        Ok(Ok(())) => info!(?plan, took_ms = took_ms(start), "encoder started once: ready for the viewers"),
        Ok(Err(e)) => info!(?plan, took_ms = took_ms(start), "encoder warm-up failed ({e}): ready anyway"),
        Err(_) => info!(?plan, took_ms = took_ms(start), "encoder not started in time: ready anyway"),
    }
}

fn set_ready() {
    match own_event(READY_EVENT) {
        Ok(raw) => {
            let event = windows::Win32::Foundation::HANDLE(raw as *mut core::ffi::c_void);
            let _ = unsafe { SetEvent(event) };
        }
        Err(e) => warn!("{READY_EVENT}: {e}"),
    }
}

/// The service's agent: waits for its service to ask it to leave (see the module
/// documentation).
pub(crate) fn on_service_request() {
    on_event(LEAVE_EVENT, "service-leave", || {
        let key = match crate::at_signin_screen() {
            true => crate::ending::SIGNIN_LEFT,
            false => crate::ending::AGENT_RESTARTING,
        };
        info!(key, "the service stops the agent: the sessions are closed first");
        crate::LEAVE.ask(key);
    });
    on_event(SUCCESSOR_EVENT, "successor", || {
        info!("the next agent is starting: this one keeps its sessions until it is ready");
        crate::SUCCEEDED.store(true, Ordering::Relaxed);
    });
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
    let window = unsafe {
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
    // Its own session leaving the console (see the module documentation).
    if let Err(e) = unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) } {
        warn!("the console leaving this session is not seen (the service stops the agent): {e}");
    }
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
            match ending(wparam.0 != 0, lparam.0 as u32) {
                Ending::SignOut => {
                    info!(
                        "the person signs out: the sessions are closed, the service starts the agent on the sign-in screen"
                    );
                    crate::LEAVE_EXIT.store(crate::ending::SIGNED_OUT_EXIT, Ordering::Relaxed);
                }
                Ending::Shutdown => {
                    info!(
                        "the computer restarts or shuts down: the sessions are closed, the viewers wait for it"
                    );
                    crate::SHUTTING_DOWN.store(true, Ordering::Relaxed);
                }
                Ending::None => return LRESULT(0),
            }
            crate::LEAVE.ask(crate::ending::AGENT_RESTARTING);
            // The process exits from `cli` once the sessions are closed;
            // returning sooner lets Windows end it before.
            std::thread::sleep(HOLD);
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            if leaves_with_console(wparam.0 as u32, crate::at_signin_screen(), crate::LEAVE.was_asked()) {
                info!(
                    "the sign-in screen's session left the console: the sessions are closed before Windows ends it"
                );
                crate::LEAVE_EXIT.store(crate::ending::SIGNIN_GONE_EXIT, Ordering::Relaxed);
                crate::LEAVE.ask(crate::ending::SIGNIN_LEFT);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// A `WM_WTSSESSION_CHANGE` with `change` (its `wParam`) makes the agent leave:
/// only the sign-in screen's (a person's agent keeps its viewers until the next
/// agent is ready, see the module documentation), only when its session leaves
/// the console, and not when it is leaving already.
fn leaves_with_console(change: u32, signin_screen: bool, leaving: bool) -> bool {
    change == WTS_CONSOLE_DISCONNECT && signin_screen && !leaving
}

/// What a `WM_ENDSESSION` announces.
#[derive(Debug, PartialEq)]
enum Ending {
    /// A sign-out that goes ahead.
    SignOut,
    /// A restart or a shut-down that goes ahead.
    Shutdown,
    /// Cancelled (an app kept the session): nothing ends.
    None,
}

/// `ending` is the message's `wParam`, `flags` its `lParam`: `ENDSESSION_LOGOFF`
/// among them for a sign-out, none of it for a restart or a shut-down.
fn ending(ending: bool, flags: u32) -> Ending {
    match (ending, flags & ENDSESSION_LOGOFF != 0) {
        (false, _) => Ending::None,
        (true, true) => Ending::SignOut,
        (true, false) => Ending::Shutdown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_end_of_the_session_announces() {
        // As seen on Windows 10 at a sign-out from the Start menu.
        assert_eq!(ending(true, 0x8000_0000), Ending::SignOut);
        assert_eq!(ending(true, 0x8000_0000 | 0x1), Ending::SignOut, "with ENDSESSION_CLOSEAPP too");
        assert_eq!(ending(false, 0x8000_0000), Ending::None, "cancelled");
        assert_eq!(ending(true, 0), Ending::Shutdown, "a restart or a shut-down");
        assert_eq!(ending(true, 0x1), Ending::Shutdown, "a restart that closes apps");
        assert_eq!(ending(false, 0), Ending::None, "a shut-down cancelled");
    }

    #[test]
    fn the_signin_screen_leaves_with_the_console() {
        assert!(leaves_with_console(WTS_CONSOLE_DISCONNECT, true, false));
        assert!(!leaves_with_console(WTS_CONSOLE_DISCONNECT, false, false), "a person's agent waits");
        assert!(!leaves_with_console(WTS_CONSOLE_DISCONNECT, true, true), "leaving already");
        // WTS_CONSOLE_CONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGON.
        for other in [1, 7, 5] {
            assert!(!leaves_with_console(other, true, false), "{other}");
        }
    }
}
