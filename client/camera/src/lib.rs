//! Camera capture for the remote camera of a session (S5, view only; design in
//! nuvira-pro docs/internal/50, protocol `StreamOpen.camera` in
//! proto/nuvira/v1/session.proto).
//!
//! THIS FILE IS THE CONTRACT between the crate and its users (the agent, and
//! on Windows the camera helper the agent starts as the signed-in person):
//! the items below must not change without updating both sides. The bodies
//! are filled in by the implementation, per OS in its own module:
//!   - Windows: Media Foundation `IMFSourceReader` with
//!     `MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING`, NV12 out (MJPEG and
//!     YUY2 decoded by Windows); `E_ACCESSDENIED` → `Error::Blocked`. Meant to
//!     run in a process of the signed-in person (not SYSTEM);
//!   - Linux: V4L2 (`v4l` crate), YUYV or MJPEG (decoded with `zune-jpeg`);
//!     `EBUSY` → `Error::Busy`, `EACCES` → `Error::Blocked`;
//!   - macOS: AVFoundation `AVCaptureSession` + `AVCaptureVideoDataOutput`
//!     (objc2), NV12 or BGRA; authorization denied/restricted →
//!     `Error::Blocked` (the first use shows macOS's own prompt).
//!
//! Frames are handed out as BGRA (what every `nuvira_codec` encoder takes):
//! the conversion from the camera's format is done here (CPU; the sizes are
//! small). Nothing here encodes or sends.

use std::time::Duration;

mod convert;
mod mode;
#[cfg(any(windows, target_os = "macos", test))]
mod slot;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod imp;
#[cfg(windows)]
#[path = "windows.rs"]
mod imp;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
#[path = "other.rs"]
mod imp;

/// A camera of the computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraInfo {
    /// Name shown to the technician ("Microsoft LifeCam HD-3000").
    pub name: String,
    /// The system's identifier (symbolic link, /dev/videoN, unique ID), used
    /// to open it; not shown.
    pub id: String,
}

/// What to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// Largest picture wanted; the nearest mode of the camera not above it
    /// (or the smallest one when all are above), aspect kept.
    pub max_width: u32,
    pub max_height: u32,
    /// Frames per second wanted (the camera's nearest rate not above it).
    pub fps: u32,
}

impl Default for Request {
    fn default() -> Self {
        Request { max_width: 1280, max_height: 720, fps: 15 }
    }
}

/// Errors, mapped by the agent to `CameraAnswer.error` keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No camera, or not this one ("@agent.camera_unavailable").
    NotFound,
    /// Used by another program ("@agent.camera_busy").
    Busy,
    /// Refused by the OS privacy settings / permissions ("@agent.camera_blocked").
    Blocked,
    /// Anything else, with a short English detail for logs ("@agent.camera_failed: …").
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NotFound => f.write_str("@agent.camera_unavailable"),
            Error::Busy => f.write_str("@agent.camera_busy"),
            Error::Blocked => f.write_str("@agent.camera_blocked"),
            Error::Failed(detail) => write!(f, "@agent.camera_failed: {detail}"),
        }
    }
}

impl std::error::Error for Error {}

/// One picture from the camera, BGRA, rows of `stride` bytes, even width and
/// height (cropped by one pixel when the camera's are odd).
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Vec<u8>,
    /// Capture time, microseconds since 1970 (`nuvira_proto::now_us()` clock).
    pub capture_us: u64,
}

/// The cameras of the computer, in a stable order (the default one first when
/// the system says which). Empty when there is none or listing fails.
pub fn list() -> Vec<CameraInfo> {
    imp::list()
}

/// An open camera; closed (light off) when dropped.
pub struct Camera {
    inner: imp::Camera,
}

impl Camera {
    /// Opens `camera` (an entry of `list()`) with the nearest mode to `req`.
    pub fn open(camera: &CameraInfo, req: Request) -> Result<Camera, Error> {
        let inner = imp::Camera::open(camera, req)?;
        let (width, height, fps) = inner.mode();
        tracing::info!("camera \"{}\" open: {width}x{height} at {fps} fps", camera.name);
        Ok(Camera { inner })
    }

    /// Size and rate of the mode opened.
    pub fn mode(&self) -> (u32, u32, u32) {
        self.inner.mode()
    }

    /// Waits for the next picture, at most `timeout`: `Ok(None)` on timeout
    /// (the camera sends nothing, e.g. covered by a privacy shutter on some
    /// models); an error when the camera went away (unplugged, taken over).
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, Error> {
        self.inner.next_frame(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The agent moves the camera to its own thread.
    #[test]
    fn camera_is_send() {
        fn send<T: Send>() {}
        send::<Camera>();
        send::<Frame>();
    }

    #[test]
    fn error_keys() {
        assert_eq!(Error::Busy.to_string(), "@agent.camera_busy");
        assert_eq!(Error::Failed("x".into()).to_string(), "@agent.camera_failed: x");
    }
}
