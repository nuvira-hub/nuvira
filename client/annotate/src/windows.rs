//! Windows: a layered, topmost, click-through window (mouse and keyboard go to
//! what is below), its pixels set with `UpdateLayeredWindow`. The DXGI capture
//! takes the desktop as composed, so the drawings are in the picture too.

use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::Win32::Foundation::{COLORREF, HWND, POINT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
    SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, OpenInputDesktop, SetThreadDesktop,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_TOPMOST, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::{Area, Surface};

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    // SAFETY: the system's default handling of our window's messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub struct Window {
    hwnd: HWND,
    area: Area,
    dc: HDC,
    bitmap: Option<(HBITMAP, HGDIOBJ, *mut u8, u32, u32)>,
    visible: bool,
    raised: Instant,
}

impl Window {
    pub fn new(area: Area) -> anyhow::Result<Self> {
        // SAFETY: plain Win32 calls; the handles are checked and kept by the window.
        unsafe {
            // The agent of the service follows the input desktop: this thread too.
            if let Ok(desktop) =
                OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x0200_0000))
            {
                let _ = SetThreadDesktop(desktop);
            }
            let instance = GetModuleHandleW(None)?;
            let class = w!("NuviraHubAnnotations");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                PCWSTR::null(),
                WS_POPUP,
                area.left,
                area.top,
                area.width as i32,
                area.height as i32,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            Ok(Self {
                hwnd,
                area,
                dc,
                bitmap: None,
                visible: false,
                raised: Instant::now() - Duration::from_secs(10),
            })
        }
    }

    /// A 32-bit top-down DIB of this size, selected in the window's DC.
    fn bitmap(&mut self, width: u32, height: u32) -> Option<*mut u8> {
        if let Some((_, _, bits, w, h)) = self.bitmap
            && (w, h) == (width, height)
        {
            return Some(bits);
        }
        self.free_bitmap();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: a DIB section owned by this window, freed in free_bitmap.
        unsafe {
            let bitmap = CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            let old = SelectObject(self.dc, bitmap.into());
            self.bitmap = Some((bitmap, old, bits as *mut u8, width, height));
        }
        Some(bits as *mut u8)
    }

    fn free_bitmap(&mut self) {
        if let Some((bitmap, old, ..)) = self.bitmap.take() {
            // SAFETY: the objects created in `bitmap`.
            unsafe {
                SelectObject(self.dc, old);
                let _ = DeleteObject(bitmap.into());
            }
        }
    }
}

impl Surface for Window {
    fn place(&mut self, area: Area) {
        self.area = area;
    }

    fn show(&mut self, pixmap: &Pixmap) {
        let (w, h) = (pixmap.width(), pixmap.height());
        let Some(bits) = self.bitmap(w, h) else { return };
        // RGBA (tiny-skia) to BGRA (GDI), both premultiplied.
        // SAFETY: the DIB holds w * h * 4 bytes.
        let dst = unsafe { std::slice::from_raw_parts_mut(bits, (w * h * 4) as usize) };
        for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(pixmap.data().as_chunks::<4>().0) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
        let position = POINT { x: self.area.left, y: self.area.top };
        let size = SIZE { cx: w as i32, cy: h as i32 };
        let origin = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: the window and the DC are ours.
        unsafe {
            let screen = GetDC(None);
            let _ = UpdateLayeredWindow(
                self.hwnd,
                Some(screen),
                Some(&position),
                Some(&size),
                Some(self.dc),
                Some(&origin),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            ReleaseDC(None, screen);
            if !self.visible {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.visible = true;
            }
            // Other topmost windows (the taskbar, a menu) come above it now and then.
            if self.raised.elapsed() > Duration::from_millis(500) {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                self.raised = Instant::now();
            }
        }
    }

    fn hide(&mut self) {
        if self.visible {
            // SAFETY: our window.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    fn pump(&mut self) {
        let mut msg = MSG::default();
        // SAFETY: the messages of this thread's windows.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.free_bitmap();
        // SAFETY: our window and DC.
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
