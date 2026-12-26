//! Privacy mode: the screen of the controlled PC turns black and its own mouse and
//! keyboard are blocked, while the technician keeps working on the real image.
//!
//! Windows (10 version 2004 or later): a black window on every screen, always on
//! top, that lets clicks through and is excluded from capture
//! (`WDA_EXCLUDEFROMCAPTURE`: screen capture does not see it); low-level hooks drop
//! the mouse and keyboard events that do not come from our own injection
//! ([`INJECTED_TAG`]). Ctrl+Alt+Del cannot be blocked: the person at the PC can
//! always lock it. The secure desktop (UAC, lock screen) is not covered.
//! macOS: see `privacy_mac.rs` (black windows in a child process left out of
//! ScreenCaptureKit, event tap for the local input).
//! Linux: X11, see `privacy_x11.rs` (gamma at zero, local devices switched off
//! through XInput, in a child process); Wayland with GNOME, see
//! `privacy_wayland.rs` (gamma at zero through Mutter, local devices grabbed by
//! root: needs the system part of unattended access); KDE Plasma 6.6 or later,
//! see `privacy_kde.rs` (black windows left out of KWin's screencast, local
//! devices grabbed by root).

use anyhow::Result;

/// What `ask` returns, on a thread of its own: `None` past `limit` (or if it
/// panicked), and the thread goes on by itself. For a compositor or an X server
/// that may not answer: it must not hold the session, or the agent's start.
#[cfg(target_os = "linux")]
fn within<T: Send + 'static>(
    limit: std::time::Duration,
    ask: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(ask());
    });
    rx.recv_timeout(limit).ok()
}

/// See [`within`].
#[cfg(target_os = "linux")]
const ANSWER_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// `dwExtraInfo` of the events injected by NuviraHub: the only ones privacy mode lets through.
#[cfg(windows)]
pub(crate) const INJECTED_TAG: usize = 0x4e55_5652; // "NUVR"

#[cfg(target_os = "macos")]
#[path = "privacy_mac.rs"]
mod mac;
#[cfg(target_os = "macos")]
pub(crate) use mac::{INJECTED_TAG, USER_DATA};

#[cfg(target_os = "linux")]
#[path = "privacy_kde.rs"]
mod kde;
#[cfg(target_os = "linux")]
#[path = "privacy_wayland.rs"]
mod wayland;
#[cfg(target_os = "linux")]
#[path = "privacy_x11.rs"]
mod x11;

/// Linux: why privacy mode cannot start in this session, if it cannot.
#[cfg(target_os = "linux")]
fn check() -> Result<()> {
    if crate::wayland_session() {
        if kde::supported() { kde::check() } else { wayland::check() }
    } else if x11::available() {
        Ok(())
    } else {
        anyhow::bail!("@agent.privacy_unsupported_linux")
    }
}

/// Privacy mode is on as long as this value lives.
pub struct Privacy {
    #[cfg(windows)]
    inner: imp::Overlay,
    #[cfg(target_os = "macos")]
    inner: mac::Overlay,
    #[cfg(target_os = "linux")]
    inner: x11::Overlay,
}

/// The system can turn on privacy mode.
pub fn available() -> bool {
    #[cfg(windows)]
    return imp::available();
    #[cfg(target_os = "macos")]
    return mac::available();
    #[cfg(target_os = "linux")]
    return check().is_ok();
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    false
}

/// A limit of privacy mode on this computer that the technician should know ("@key"),
/// or none. Windows: an agent below high integrity (started by the user, not by the
/// service) cannot hold back the input going to administrator windows (UIPI).
pub fn limit() -> Option<&'static str> {
    #[cfg(windows)]
    if !imp::high_integrity() {
        return Some("@agent.privacy_limit_service");
    }
    None
}

/// Turns privacy mode on; `message` is shown on the black screen to the person at the PC.
/// `hide_from_capture` gets the process whose windows the screen capture must leave
/// out (macOS: the black screens are another process), before they turn black.
pub fn start(message: &str, hide_from_capture: &dyn Fn(u32)) -> Result<Privacy> {
    #[cfg(windows)]
    let privacy = {
        let _ = hide_from_capture;
        Privacy { inner: imp::Overlay::start(message)? }
    };
    #[cfg(target_os = "macos")]
    let privacy = Privacy { inner: mac::Overlay::start(message, hide_from_capture)? };
    #[cfg(target_os = "linux")]
    let privacy = {
        let _ = hide_from_capture;
        Privacy { inner: x11::Overlay::start(message)? }
    };
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    let privacy = {
        let _ = (message, hide_from_capture);
        anyhow::bail!("@agent.privacy_unsupported")
    };
    #[allow(unreachable_code)]
    Ok(privacy)
}

/// macOS and Linux: runs the privacy child process when the program was started
/// as it (and never returns then). Call it first thing in `main`.
pub fn overlay_if_asked() {
    #[cfg(target_os = "macos")]
    mac::overlay_if_asked();
    #[cfg(target_os = "linux")]
    x11::overlay_if_asked();
}

/// Linux: undoes a privacy mode left on by a killed process (local devices still
/// off, black screens). Call it when the agent starts. Other systems: nothing.
pub fn recover() {
    #[cfg(target_os = "linux")]
    if crate::wayland_session() {
        if kde::supported() {
            kde::recover();
        } else {
            wayland::recover();
        }
    } else {
        x11::recover();
    }
}

impl Privacy {
    /// False once it ended by itself. Linux: its process gave up (root's service
    /// gone, the desktop closed); elsewhere it never does.
    pub fn alive(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        return self.inner.alive();
        #[cfg(not(target_os = "linux"))]
        true
    }

    /// Ends privacy mode (as dropping it does).
    pub fn stop(self) {}
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
impl Drop for Privacy {
    fn drop(&mut self) {
        self.inner.stop();
    }
}

#[cfg(windows)]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::sync::mpsc;

    use anyhow::{Result, anyhow, bail};
    use tracing::{debug, info, warn};
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
        DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint,
        EnumDisplayMonitors, FW_NORMAL, FillRect, GetMonitorInfoW, HDC, HFONT, HGDIOBJ, HMONITOR,
        MONITORINFO, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC_EX, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON,
        VK_MBUTTON, VK_MENU, VK_RBUTTON, VK_SHIFT, VK_XBUTTON1, VK_XBUTTON2,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetWindowDisplayAffinity, HC_ACTION, HTTRANSPARENT, HWND_TOPMOST, KBDLLHOOKSTRUCT,
        LWA_ALPHA, MA_NOACTIVATE, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, RegisterClassExW,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetLayeredWindowAttributes, SetTimer,
        SetWindowDisplayAffinity, SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage,
        UnhookWindowsHookEx, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_CLOSE,
        WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WM_TIMER,
        WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP, XBUTTON1, XBUTTON2,
    };
    use windows::core::{BOOL, w};

    use super::INJECTED_TAG;

    /// First build with `WDA_EXCLUDEFROMCAPTURE` (Windows 10 version 2004): before
    /// it the flag acts as `WDA_MONITOR` and the technician would see black.
    const MIN_BUILD: u32 = 19041;
    /// The screens changed: the windows are created again.
    const WM_REBUILD: u32 = WM_APP + 1;
    /// How often the windows go back on top of those that became topmost after them.
    const TOPMOST_MS: u32 = 500;

    pub fn available() -> bool {
        let mut info =
            OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
        unsafe { RtlGetVersion(&mut info) }.is_ok() && info.dwBuildNumber >= MIN_BUILD
    }

    /// The process runs at high integrity or above (elevated, or SYSTEM as the
    /// service): only then do its hooks see the input going to administrator windows.
    pub fn high_integrity() -> bool {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
            TokenIntegrityLevel,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        /// `SECURITY_MANDATORY_HIGH_RID`.
        const HIGH: u32 = 0x3000;
        // SAFETY: the process's own token, read into a buffer large enough and closed;
        // the label's SID points into that buffer.
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut buf = [0u64; 32];
            let mut len = 0;
            let ok = GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr().cast()),
                size_of_val(&buf) as u32,
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            if !ok {
                return false;
            }
            let sid = (*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
            let count = *GetSidSubAuthorityCount(sid);
            count > 0 && *GetSidSubAuthority(sid, u32::from(count) - 1) >= HIGH
        }
    }

    pub struct Overlay {
        thread_id: u32,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Overlay {
        pub fn start(message: &str) -> Result<Self> {
            if !available() {
                bail!("@agent.privacy_unsupported");
            }
            let message: Vec<u16> = message.encode_utf16().collect();
            let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
            let thread =
                std::thread::Builder::new().name("privacy".into()).spawn(move || run(message, ready_tx))?;
            match ready_rx.recv() {
                Ok(Ok(thread_id)) => {
                    release_held();
                    info!("privacy mode on");
                    Ok(Self { thread_id, thread: Some(thread) })
                }
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(anyhow!("{e}"))
                }
                Err(_) => {
                    let _ = thread.join();
                    bail!("privacy thread ended");
                }
            }
        }

        pub fn stop(&mut self) {
            let Some(thread) = self.thread.take() else { return };
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            let _ = thread.join();
            info!("privacy mode off");
        }
    }

    /// Lets go of the keys and buttons down when the hooks came: the hooks drop the
    /// person's own releases, and those keys would stay down for the technician.
    /// Not before the hooks: a held key repeats and would be down again.
    fn release_held() {
        let inputs = releases(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0);
        if !inputs.is_empty() {
            let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
            debug!(held = inputs.len(), sent, "keys held at the PC released");
        }
    }

    /// The releases, marked as ours, of the keys and buttons that are `down`.
    fn releases(down: impl Fn(VIRTUAL_KEY) -> bool) -> Vec<INPUT> {
        let mut inputs = Vec::new();
        for (vk, flags, data) in [
            (VK_LBUTTON, MOUSEEVENTF_LEFTUP, 0),
            (VK_RBUTTON, MOUSEEVENTF_RIGHTUP, 0),
            (VK_MBUTTON, MOUSEEVENTF_MIDDLEUP, 0),
            (VK_XBUTTON1, MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (VK_XBUTTON2, MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        ] {
            if down(vk) {
                let mi = MOUSEINPUT { mouseData: data, dwFlags: flags, dwExtraInfo: INJECTED_TAG, ..Default::default() };
                inputs.push(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi } });
            }
        }
        // Shift, Ctrl and Alt have a code for each side besides the common one.
        for vk in (0x08..=0xfe).map(VIRTUAL_KEY).filter(|vk| ![VK_SHIFT, VK_CONTROL, VK_MENU].contains(vk)) {
            if down(vk) {
                let scan = unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC_EX) } as u16;
                let extended = if scan >> 8 == 0xe0 { KEYEVENTF_EXTENDEDKEY } else { Default::default() };
                let ki = KEYBDINPUT {
                    wVk: vk,
                    wScan: scan & 0xff,
                    dwFlags: KEYEVENTF_KEYUP | extended,
                    time: 0,
                    dwExtraInfo: INJECTED_TAG,
                };
                inputs.push(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } });
            }
        }
        inputs
    }

    #[cfg(test)]
    mod release_tests {
        use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LCONTROL, VK_RCONTROL};

        use super::*;

        /// Built only, never sent.
        #[test]
        fn held_keys_and_buttons_are_released_as_ours() {
            assert!(releases(|_| false).is_empty());
            let held = [VK_XBUTTON2, VK_CONTROL, VK_LCONTROL, VK_RCONTROL];
            let inputs = releases(|vk| held.contains(&vk));
            assert_eq!(inputs.len(), 3, "the common code of Ctrl left out");
            let button = unsafe { inputs[0].Anonymous.mi };
            assert_eq!((button.dwFlags, button.mouseData), (MOUSEEVENTF_XUP, u32::from(XBUTTON2)));
            assert_eq!(button.dwExtraInfo, INJECTED_TAG);
            for (input, vk, flags) in [
                (inputs[1], VK_LCONTROL, KEYEVENTF_KEYUP),
                (inputs[2], VK_RCONTROL, KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY),
            ] {
                let key = unsafe { input.Anonymous.ki };
                assert_eq!((key.wVk, key.wScan, key.dwFlags), (vk, 0x1d, flags));
                assert_eq!(key.dwExtraInfo, INJECTED_TAG);
            }
        }
    }

    thread_local! {
        /// Text shown on the black screens (UTF-16).
        static MESSAGE: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
        static FONT: Cell<Option<HFONT>> = const { Cell::new(None) };
        /// A rebuild is already queued (every window receives WM_DISPLAYCHANGE).
        static REBUILD_QUEUED: Cell<bool> = const { Cell::new(false) };
    }

    /// The privacy thread: windows, hooks and their message loop, until WM_QUIT.
    fn run(message: Vec<u16>, ready: mpsc::Sender<Result<u32, String>>) {
        MESSAGE.with(|m| *m.borrow_mut() = message);
        let thread_id = unsafe { GetCurrentThreadId() };
        let mut windows = match create_windows() {
            Ok(windows) => windows,
            Err(e) => {
                warn!("privacy mode: {e:#}");
                let _ = ready.send(Err(format!("{e:#}")));
                return;
            }
        };
        let hmod = unsafe { GetModuleHandleW(None) }.ok().map(Into::into);
        let hooks = unsafe {
            (
                SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hmod, 0),
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), hmod, 0),
            )
        };
        let (mouse, keyboard) = match hooks {
            (Ok(m), Ok(k)) => (m, k),
            (m, k) => {
                warn!(
                    "privacy mode: input hooks not installed ({:?}, {:?})",
                    m.as_ref().err(),
                    k.as_ref().err()
                );
                for hook in [m, k].into_iter().flatten() {
                    let _ = unsafe { UnhookWindowsHookEx(hook) };
                }
                destroy_windows(&mut windows);
                let _ = ready.send(Err("@agent.privacy_failed".into()));
                return;
            }
        };
        let _ = ready.send(Ok(thread_id));

        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
            if msg.hwnd.is_invalid() && msg.message == WM_REBUILD {
                REBUILD_QUEUED.set(false);
                destroy_windows(&mut windows);
                match create_windows() {
                    Ok(new) => windows = new,
                    // Without windows the input stays blocked: the session ends it.
                    Err(e) => warn!("privacy mode: windows not created again: {e:#}"),
                }
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = unsafe { UnhookWindowsHookEx(mouse) };
        let _ = unsafe { UnhookWindowsHookEx(keyboard) };
        destroy_windows(&mut windows);
        if let Some(font) = FONT.take() {
            let _ = unsafe { DeleteObject(HGDIOBJ(font.0)) };
        }
    }

    /// One black window for each screen, checked to be excluded from capture.
    fn create_windows() -> Result<Vec<HWND>> {
        let instance = unsafe { GetModuleHandleW(None) }?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("NuviraPrivacy"),
            ..Default::default()
        };
        // Fails harmlessly when the class is already registered (a second start).
        unsafe { RegisterClassExW(&class) };

        let mut windows = Vec::new();
        for rect in monitors() {
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("NuviraPrivacy"),
                    w!("NuviraHub"),
                    WS_POPUP,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
            };
            let hwnd = match hwnd {
                Ok(hwnd) => hwnd,
                Err(e) => {
                    destroy_windows(&mut windows);
                    bail!("window not created: {e}");
                }
            };
            windows.push(hwnd);
            let excluded = unsafe {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
                SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).and_then(|()| {
                    let mut affinity = 0u32;
                    GetWindowDisplayAffinity(hwnd, &mut affinity).map(|()| affinity)
                })
            };
            // Shown only once it is certain the capture will not see it: otherwise the
            // technician would get black too.
            if !matches!(excluded, Ok(a) if a == WDA_EXCLUDEFROMCAPTURE.0) {
                warn!("privacy mode: window not excluded from capture ({excluded:?})");
                destroy_windows(&mut windows);
                bail!("@agent.privacy_unsupported");
            }
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                SetTimer(Some(hwnd), 1, TOPMOST_MS, None);
            }
        }
        if windows.is_empty() {
            bail!("no screens");
        }
        debug!(screens = windows.len(), "privacy windows");
        Ok(windows)
    }

    fn destroy_windows(windows: &mut Vec<HWND>) {
        for hwnd in windows.drain(..) {
            let _ = unsafe { DestroyWindow(hwnd) };
        }
    }

    /// Rectangles of the screens, in physical pixels (the process is DPI aware).
    fn monitors() -> Vec<RECT> {
        unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
            let rects = unsafe { &mut *(data.0 as *mut Vec<RECT>) };
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
                rects.push(info.rcMonitor);
            }
            BOOL(1)
        }
        let mut rects = Vec::<RECT>::new();
        unsafe {
            let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut rects as *mut _ as isize));
        }
        rects
    }

    unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER => {
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                if !REBUILD_QUEUED.replace(true) {
                    let _ =
                        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_REBUILD, WPARAM(0), LPARAM(0)) };
                }
                LRESULT(0)
            }
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            // Only the end of privacy mode closes the windows.
            WM_CLOSE => LRESULT(0),
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Black, with the message in grey in the middle.
    fn paint(hwnd: HWND) {
        let mut ps = PAINTSTRUCT::default();
        let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
        let mut client = RECT::default();
        let _ = unsafe { GetClientRect(hwnd, &mut client) };
        unsafe {
            let black = CreateSolidBrush(COLORREF(0));
            FillRect(hdc, &client, black);
            let _ = DeleteObject(HGDIOBJ(black.0));
        }
        let font = FONT.get().unwrap_or_else(|| {
            let height = (client.bottom - client.top) / 40;
            let font = unsafe {
                CreateFontW(
                    height.max(16),
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Segoe UI"),
                )
            };
            FONT.set(Some(font));
            font
        });
        let mut text = MESSAGE.with(|m| m.borrow().clone());
        if !text.is_empty() {
            unsafe {
                let old = SelectObject(hdc, HGDIOBJ(font.0));
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x00a0_a0a0));
                // A column two thirds of the screen wide; DT_CALCRECT gives its height.
                let width = (client.right - client.left) * 2 / 3;
                let mut rect = RECT { left: 0, top: 0, right: width, bottom: 0 };
                let format = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX;
                DrawTextW(hdc, &mut text, &mut rect, format | DT_CALCRECT);
                let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
                let left = client.left + (client.right - client.left - w) / 2;
                let top = client.top + (client.bottom - client.top - h) / 2;
                let mut rect = RECT { left, top, right: left + w, bottom: top + h };
                DrawTextW(hdc, &mut text, &mut rect, format);
                SelectObject(hdc, old);
            }
        }
        let _ = unsafe { EndPaint(hwnd, &ps) };
    }

    /// Lets through only the events injected by NuviraHub.
    unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let event = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            if event.dwExtraInfo != INJECTED_TAG {
                return LRESULT(1);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }

    unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if event.dwExtraInfo != INJECTED_TAG {
                return LRESULT(1);
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod within_tests {
    use std::time::Duration;

    #[test]
    fn an_answer_that_does_not_come_is_given_up() {
        assert_eq!(super::within(Duration::from_secs(5), || 7), Some(7));
        let (_held, never) = std::sync::mpsc::channel::<()>();
        assert_eq!(super::within(Duration::from_millis(50), move || never.recv().is_ok()), None);
    }
}

#[cfg(all(test, windows))]
mod tests {
    /// The integrity level read from the token is the one Windows reports for the
    /// process (`whoami /groups`: S-1-16-12288 high, S-1-16-16384 system).
    #[test]
    fn integrity_matches_whoami() {
        let out = std::process::Command::new("whoami").arg("/groups").output().expect("whoami");
        let groups = String::from_utf8_lossy(&out.stdout);
        let high = groups.contains("S-1-16-12288") || groups.contains("S-1-16-16384");
        assert_eq!(super::imp::high_integrity(), high);
        assert_eq!(super::limit().is_some(), !high);
    }
}
