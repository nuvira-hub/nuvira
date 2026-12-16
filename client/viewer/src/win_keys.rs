//! Windows: the Windows key goes to the remote computer.
//!
//! Windows acts on its own key combinations before any program sees them: Win+C,
//! Win+A, Win+S, Win+V and the others opened Copilot, the quick settings, the
//! search or the clipboard history on the PC in front of you, and the remote
//! computer got nothing (towards a Mac, Win is Cmd: Win+C did not copy). A
//! low-level keyboard hook, as Remote Desktop and the other remote desktop
//! programs have, takes the Windows key while the session's window is in front
//! with the keyboard and passes it to the window as a key of the session
//! ([`NetEvent::HookedKey`]); Windows never sees it held, so the keys typed with it
//! reach the window as usual and the remote computer gets the combination.
//! Win+L and Ctrl+Alt+Del stay with Windows (no program can take them).

use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};

use tracing::{debug, warn};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_REMOVE, RegisterRawInputDevices};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GA_ROOT, GUITHREADINFO, GetAncestor, GetForegroundWindow,
    GetGUIThreadInfo, GetMessageW, GetWindowThreadProcessId, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_UP, MSG,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
};
use winit::event_loop::EventLoopProxy;

use crate::net::NetEvent;

const VK_LWIN: u32 = 0x5B;
const VK_RWIN: u32 = 0x5C;

/// The session window while its keys go to the remote computer (0: not now).
static TARGET: AtomicIsize = AtomicIsize::new(0);
/// The Windows keys taken by the hook and still held (bit 0 left, bit 1 right):
/// their release is taken too, wherever the keyboard is by then.
static HELD: AtomicU8 = AtomicU8::new(0);
static PROXY: Mutex<Option<EventLoopProxy<NetEvent>>> = Mutex::new(None);

/// The hook's thread; the hook is removed and the thread ends when dropped.
pub(crate) struct WinKeyHook {
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WinKeyHook {
    /// Installs the hook on a thread of its own, which does nothing else: Windows
    /// waits for the hook at every key of the PC and drops a hook that answers late,
    /// and the window's thread is busy drawing and decoding.
    pub(crate) fn install(proxy: EventLoopProxy<NetEvent>) -> Option<Self> {
        stop_raw_keyboard();
        *PROXY.lock().unwrap_or_else(|e| e.into_inner()) = Some(proxy);
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("windows-key".into())
            .spawn(move || {
                // SAFETY: a module handle of this process and a hook procedure that
                // lives as long as the program; the hook is removed on this thread.
                unsafe {
                    let module = GetModuleHandleW(None).ok().map(Into::into);
                    let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), module, 0) {
                        Ok(hook) => hook,
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    };
                    let _ = tx.send(Ok(GetCurrentThreadId()));
                    // The hook runs inside this loop, until `drop` posts WM_QUIT.
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(hook);
                }
            })
            .ok()?;
        match rx.recv() {
            Ok(Ok(thread_id)) => {
                debug!("Windows key hook installed");
                Some(Self { thread_id, thread: Some(thread) })
            }
            Ok(Err(e)) => {
                warn!("Windows key not taken for the session: {e}");
                None
            }
            Err(_) => None,
        }
    }
}

impl Drop for WinKeyHook {
    fn drop(&mut self) {
        TARGET.store(0, Ordering::Relaxed);
        // SAFETY: a message to the hook's thread, which ends its loop.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Stops the keyboard's raw input, which winit asks for together with the mouse's
/// (the viewer reads only raw mouse buttons, and only on X11). While a window of
/// a process with raw keyboard input was in front, Windows did not call the
/// low-level hooks for the key presses, only for the releases (those of every
/// program, not only this one), and Win+C still opened Copilot: Windows 10 test
/// PC, 2026-12-16.
fn stop_raw_keyboard() {
    // Generic desktop page, keyboard usage; removed for the whole process.
    let keyboard = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x06,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: Default::default(),
    };
    // SAFETY: one valid RAWINPUTDEVICE, with its size.
    if let Err(e) = unsafe { RegisterRawInputDevices(&[keyboard], size_of::<RAWINPUTDEVICE>() as u32) } {
        debug!("keyboard raw input not removed: {e}");
    }
}

/// The window whose session gets the Windows key, or `None` while nothing is
/// sent (only watching, input refused by the person at the remote computer).
pub(crate) fn set_target(window: Option<isize>) {
    let window = window.unwrap_or(0);
    if TARGET.swap(window, Ordering::Relaxed) != window {
        debug!(window, "Windows key: session window");
    }
}

/// The session window is in front and has the keyboard (not a dialog of it, not
/// the chat's text box, another program's window).
fn session_has_keyboard() -> bool {
    let target = TARGET.load(Ordering::Relaxed);
    if target == 0 {
        return false;
    }
    // SAFETY: plain queries of the foreground window and its thread's focus.
    unsafe {
        let front = GetForegroundWindow();
        if front.0 as isize != target {
            debug!(front = front.0 as isize, target, "Windows key left to Windows: another window in front");
            return false;
        }
        let thread = GetWindowThreadProcessId(front, None);
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        if GetGUIThreadInfo(thread, &mut info).is_err() {
            return false;
        }
        // The focus can be on a child of the window (the toolbar's web view draws in
        // one): what counts is the top-level window it belongs to. No focus at all
        // counts too: Windows then sends the keys to the active window, the session's
        // (as WM_SYSKEYDOWN). The window is in that state when it is brought to the
        // front without a click inside it, as just after it opened: the Windows key
        // acted on this PC and reached the remote computer as well, where it stayed
        // held, because without the focus the window is never told it lost the
        // keyboard (Windows 10 to Windows 11, 2026-12-16).
        let focus = info.hwndFocus;
        let has = focus.is_invalid() || GetAncestor(focus, GA_ROOT) == front;
        if !has {
            debug!(focus = focus.0 as isize, target, "Windows key left to Windows: focus elsewhere");
        }
        has
    }
}

/// What the hook does with a key: `Some((code, down))` to take it from Windows
/// and give it to the session.
fn decide(vk: u32, up: bool, held: u8, session: impl FnOnce() -> bool) -> (Option<(&'static str, bool)>, u8) {
    let (bit, code) = match vk {
        VK_LWIN => (1, "MetaLeft"),
        VK_RWIN => (2, "MetaRight"),
        _ => return (None, held),
    };
    match up {
        // The release of a key taken at its press is taken too, so that Windows does
        // not see a release without its press, and the remote computer lets it go.
        true if held & bit != 0 => (Some((code, false)), held & !bit),
        true => (None, held),
        // Repeats of a key already taken stay taken, but are not passed on again.
        false if held & bit != 0 => (Some((code, true)), held),
        false if session() => (Some((code, true)), held | bit),
        false => (None, held),
    }
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION lparam points to the event's KBDLLHOOKSTRUCT.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let up = event.flags.0 & LLKHF_UP.0 != 0;
        let held = HELD.load(Ordering::Relaxed);
        let (key, now) = decide(event.vkCode, up, held, session_has_keyboard);
        if let Some((code, down)) = key {
            HELD.store(now, Ordering::Relaxed);
            let repeat = down && held == now;
            if !repeat && let Some(proxy) = PROXY.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                debug!(code, down, "Windows key taken for the session");
                let _ = proxy.send_event(NetEvent::HookedKey { code, down });
            }
            return LRESULT(1);
        }
    }
    // SAFETY: passes the event on, as every hook must.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_key_goes_to_the_session_while_it_has_the_keyboard() {
        // Not in front: Windows keeps it.
        assert_eq!(decide(VK_LWIN, false, 0, || false), (None, 0));
        // In front: taken, held.
        assert_eq!(decide(VK_LWIN, false, 0, || true), (Some(("MetaLeft", true)), 1));
        // Repeats stay taken (the caller does not pass them on).
        assert_eq!(decide(VK_LWIN, false, 1, || false), (Some(("MetaLeft", true)), 1));
        // Released elsewhere: still taken, so Windows does not open Start.
        assert_eq!(decide(VK_LWIN, true, 1, || false), (Some(("MetaLeft", false)), 0));
        // A release whose press Windows had: Windows' too.
        assert_eq!(decide(VK_LWIN, true, 0, || true), (None, 0));
        // The right one on its own bit.
        assert_eq!(decide(VK_RWIN, false, 1, || true), (Some(("MetaRight", true)), 3));
        assert_eq!(decide(VK_RWIN, true, 3, || true), (Some(("MetaRight", false)), 1));
        // Other keys go the usual way (the window), with or without Win held.
        assert_eq!(decide(0x43, false, 1, || true), (None, 1));
        assert_eq!(decide(0x43, true, 0, || true), (None, 0));
    }
}
