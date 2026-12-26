//! Screen capture.
//!
//! Each system has its own implementation behind the [`Capturer`] trait:
//! - Windows: DXGI Desktop Duplication (`windows.rs`);
//! - macOS: ScreenCaptureKit (`macos.rs`);
//! - Linux on Wayland: the remote desktop portal and PipeWire (`linux.rs`);
//! - Linux on X11: the root window through MIT-SHM (`ShmGetImage`), plain
//!   `GetImage` without the extension (`x11.rs`).

use std::time::Duration;

mod all;
#[cfg(windows)]
pub mod awake;
#[cfg(windows)]
pub mod desktop;
#[cfg(windows)]
mod gdi;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub mod dmabuf;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
mod macos_pointer;
pub mod resolution;
pub mod wallpaper;
mod synthetic;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

pub use all::{ALL_DISPLAYS, AllCapturer};
pub use synthetic::SyntheticCapturer;
#[cfg(windows)]
pub use windows::{release_warm_device, warm_device};

/// All the screens at once ([`AllCapturer`]): where its picture starts in the
/// virtual desktop. Its screens publish the pointer in its coordinates and leave the
/// drawing to it. Process-wide: the agent runs one capture pipeline at a time.
static NESTED: std::sync::Mutex<Option<(i32, i32)>> = std::sync::Mutex::new(None);

/// Set by [`AllCapturer`] while it lives.
pub(crate) fn set_nested(origin: Option<(i32, i32)>) {
    *NESTED.lock().unwrap_or_else(|e| e.into_inner()) = origin;
}

pub(crate) fn nested() -> Option<(i32, i32)> {
    *NESTED.lock().unwrap_or_else(|e| e.into_inner())
}

/// A screen connected to the system.
#[derive(Debug, Clone)]
pub struct Display {
    pub index: usize,
    pub name: String,
    /// Position in the virtual desktop, in physical pixels.
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Captured image in 8-bit BGRA format.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Bytes per row (may be larger than `width * 4`).
    pub stride: usize,
    pub data: Vec<u8>,
    /// System clock in microseconds at capture time.
    pub captured_us: u64,
    /// GPU mode (Windows): the image is in this BGRA texture and `data` is empty.
    #[cfg(windows)]
    pub texture: Option<::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    /// Linux, when the encoder imports DMA-BUFs: the image is in this DMA-BUF and `data` is empty.
    #[cfg(target_os = "linux")]
    pub dmabuf: Option<std::sync::Arc<dmabuf::DmaBuf>>,
    /// macOS, when the encoder takes them: the image is in this ScreenCaptureKit
    /// buffer (an IOSurface, on the GPU) and `data` is empty.
    #[cfg(target_os = "macos")]
    pub pixel_buffer: Option<std::sync::Arc<macos::PixelBuffer>>,
}

/// Context of a capture error that trying again does not cure: the graphics device
/// the capture was opened on is gone (the driver restarted or was updated, the card
/// was reset). The capture must be opened again.
#[derive(Debug)]
pub struct DeviceLost;

impl std::fmt::Display for DeviceLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the graphics device was lost")
    }
}

/// Whether a capture error says so (see [`DeviceLost`]).
pub fn device_lost(e: &anyhow::Error) -> bool {
    e.downcast_ref::<DeviceLost>().is_some()
}

pub trait Capturer: Send {
    fn display(&self) -> &Display;

    /// Waits up to `timeout` for a new image. `None` if the screen did not change.
    fn next_frame(&mut self, timeout: Duration) -> anyhow::Result<Option<&Frame>>;

    /// Last captured image (to encode it again when a keyframe is needed on a still screen).
    fn last_frame(&self) -> Option<&Frame>;

    /// Switches to GPU mode: frames stay in Direct3D 11 textures on this device,
    /// to be shared with the hardware encoder. `None` if the source does not support it.
    #[cfg(windows)]
    fn enable_gpu_output(&mut self) -> Option<::windows::Win32::Graphics::Direct3D11::ID3D11Device> {
        None
    }

    /// Windows: the slower capture (GDI) because DXGI refused this screen when it was
    /// opened, as it does while the display is off. [`best_works`] says when opening
    /// it again gives DXGI.
    #[cfg(windows)]
    fn second_best(&self) -> bool {
        false
    }

    /// macOS: frames stay in ScreenCaptureKit's buffers ([`Frame::pixel_buffer`]),
    /// for VideoToolbox to encode with no copy. Whether the source does it.
    #[cfg(target_os = "macos")]
    fn enable_pixel_buffers(&mut self) -> bool {
        false
    }
}

/// List of the available screens.
pub fn displays() -> anyhow::Result<Vec<Display>> {
    #[cfg(windows)]
    return match windows::displays() {
        Ok(list) if !list.is_empty() && !force_gdi() => Ok(list),
        // Without DXGI (some Remote Desktop sessions), as GDI sees them.
        _ => Ok(gdi::displays()),
    };
    #[cfg(target_os = "linux")]
    return if wayland() { Ok(linux::displays()) } else { x11::displays() };
    #[cfg(target_os = "macos")]
    return macos::displays();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    anyhow::bail!("screen capture is not available on this system yet");
}

/// The monitors and their places, to notice a change of them while a session goes
/// on: cheap enough to ask twice a second. Names and places as in [`displays`],
/// the indexes may differ. `None` where the system does not tell (Wayland, whose
/// screens are the ones the person shared) or asking costs too much (macOS).
pub fn layout() -> Option<Vec<Display>> {
    // The placeholder of a session without a display is not a screen.
    #[cfg(windows)]
    return Some(gdi::displays().into_iter().filter(|d| d.name != gdi::NO_DISPLAY).collect());
    #[cfg(target_os = "linux")]
    return if wayland() { None } else { x11::displays().ok() };
    #[cfg(not(any(windows, target_os = "linux")))]
    None
}

/// Opens capture of the given screen (the primary one if `None`, all of them with
/// [`ALL_DISPLAYS`]).
pub fn open(index: Option<usize>) -> anyhow::Result<Box<dyn Capturer>> {
    #[cfg(windows)]
    {
        if index == Some(ALL_DISPLAYS) {
            let screens = displays()?;
            return Ok(Box::new(AllCapturer::new(|i| open_one(Some(i)), &screens)?));
        }
        open_one(index)
    }
    #[cfg(target_os = "linux")]
    {
        if wayland() {
            linux::open(index)
        } else {
            x11::open(index)
        }
    }
    #[cfg(target_os = "macos")]
    {
        if index == Some(ALL_DISPLAYS) {
            let screens = macos::common_displays()?;
            return Ok(Box::new(AllCapturer::new(macos::open_common, &screens)?));
        }
        macos::open(index)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = index;
        anyhow::bail!("screen capture is not available on this system yet");
    }
}

/// Whether DXGI would capture screen `index` now (all of them with
/// [`ALL_DISPLAYS`]): opens it and lets it go.
#[cfg(windows)]
pub fn best_works(index: usize) -> bool {
    let works = |i| match windows::DxgiCapturer::new(Some(i)) {
        Ok(_) => true,
        Err(e) => {
            tracing::debug!("DXGI capture still not available: {e:#}");
            false
        }
    };
    match index {
        ALL_DISPLAYS => windows::displays().is_ok_and(|all| all.len() > 1 && all.iter().all(|d| works(d.index))),
        _ => works(index),
    }
}

/// The windows of process `pid` are left out of the capture from now on (privacy
/// mode on macOS: the black screens are another process). Waits a little for
/// the running capture to apply it. Other systems: nothing to do.
pub fn hide_process(pid: u32) {
    #[cfg(target_os = "macos")]
    macos::hide_process(pid);
    #[cfg(not(target_os = "macos"))]
    let _ = pid;
}

/// The screen of the person's session is locked and its image cannot be captured
/// (macOS, GNOME): the capture sends a placeholder meanwhile.
pub fn screen_locked() -> bool {
    #[cfg(target_os = "macos")]
    return macos::screen_locked();
    #[cfg(target_os = "linux")]
    return linux::screen_locked();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    false
}

/// macOS, fast user switching: see [`macos::session_behind`].
#[cfg(target_os = "macos")]
pub use macos::session_behind;

/// While [`screen_locked`], the keyboard still reaches the lock screen: on macOS
/// through the virtual HID keyboard of `nuvira service hid-run` (the lock screen
/// drops every synthetic event), when it is installed. GNOME closes the input with
/// the screen.
pub fn lock_screen_takes_input() -> bool {
    cfg!(target_os = "macos") && std::path::Path::new("/var/run/nuvira-hid.sock").exists()
}

#[cfg(target_os = "linux")]
pub use linux::set_dmabuf_modifiers;

/// A Wayland session (capture through the portal); otherwise X11.
#[cfg(target_os = "linux")]
pub fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// `NUVIRA_CAPTURE=gdi`: GDI capture even where DXGI works (tests).
#[cfg(windows)]
fn force_gdi() -> bool {
    std::env::var("NUVIRA_CAPTURE").is_ok_and(|v| v.eq_ignore_ascii_case("gdi"))
}

/// DXGI Desktop Duplication, or GDI where it is not available (some Remote Desktop
/// sessions, virtual machines).
#[cfg(windows)]
fn open_one(index: Option<usize>) -> anyhow::Result<Box<dyn Capturer>> {
    let refused = !force_gdi();
    if refused {
        match windows::DxgiCapturer::new(index) {
            Ok(capturer) => return Ok(Box::new(capturer)),
            Err(e) => tracing::info!("DXGI capture not available ({e:#}): GDI capture"),
        }
    }
    let screens = gdi::displays();
    let display = match index {
        Some(i) => screens.into_iter().find(|d| d.index == i),
        None => screens.into_iter().find(|d| d.primary),
    }
    .ok_or_else(|| anyhow::anyhow!("screen not found"))?;
    Ok(Box::new(gdi::GdiCapturer::new(display, refused)?))
}
