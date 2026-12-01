//! Linux: V4L2 (`v4l` crate), memory-mapped buffers. YUYV, NV12 or MJPEG
//! (decoded with `zune-jpeg`), converted to BGRA here.
//!
//! The process is the signed-in person's (systemd user unit): logind's
//! `uaccess` gives the cameras of the seat to them, no group needed.

use std::io;
use std::time::{Duration, Instant};

use v4l::buffer::{Flags as BufferFlags, Type};
use v4l::capability::Flags;
use v4l::device::Device;
use v4l::format::{Format, FourCC};
use v4l::fraction::Fraction;
use v4l::frameinterval::FrameIntervalEnum;
use v4l::framesize::FrameSizeEnum;
use v4l::io::mmap::Stream;
use v4l::io::traits::{CaptureStream, Stream as _};
use v4l::video::Capture;
use v4l::video::capture::Parameters;

use crate::convert::{even, jpeg_to_bgra, nv12_to_bgra, yuyv_to_bgra};
use crate::mode::{Mode, choose};
use crate::{CameraInfo, Error, Frame, Request};

const YUYV: [u8; 4] = *b"YUYV";
const NV12: [u8; 4] = *b"NV12";
const MJPG: [u8; 4] = *b"MJPG";
const JPEG: [u8; 4] = *b"JPEG";

/// Buffers asked to the driver.
const BUFFERS: u32 = 4;

// errno values (Linux).
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const ENXIO: i32 = 6;
const EAGAIN: i32 = 11;
const EACCES: i32 = 13;
const EBUSY: i32 = 16;
const ENODEV: i32 = 19;

const POLLIN: i16 = 1;

/// V4L2 errors → the crate's errors.
fn map_io(e: io::Error, what: &str) -> Error {
    match e.raw_os_error() {
        Some(EBUSY) => Error::Busy,
        Some(EACCES | EPERM) => Error::Blocked,
        Some(ENOENT | ENODEV | ENXIO) => Error::NotFound,
        _ => Error::Failed(format!("{what}: {e}")),
    }
}

/// Preference among the formats this crate converts: YUYV (no decoding), NV12,
/// then MJPEG. `None` for the others.
fn rank(fourcc: &[u8; 4]) -> Option<u8> {
    match *fourcc {
        YUYV => Some(0),
        NV12 => Some(1),
        MJPG | JPEG => Some(2),
        _ => None,
    }
}

/// The /dev/videoN nodes, by N.
fn nodes() -> Vec<(u32, String)> {
    let mut nodes: Vec<(u32, String)> = std::fs::read_dir("/dev")
        .map(|dir| {
            dir.flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let n = name.strip_prefix("video")?.parse().ok()?;
                    Some((n, format!("/dev/{name}")))
                })
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes
}

fn sysfs(n: u32, attr: &str) -> Option<String> {
    std::fs::read_to_string(format!("/sys/class/video4linux/video{n}/{attr}"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Card name and capture capability (the `v4l` crate panics on a card name cut
/// inside a UTF-8 character: then the sysfs name).
fn query(dev: &Device) -> Option<(String, bool)> {
    let caps = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dev.query_caps())).ok()?.ok()?;
    let capture =
        caps.capabilities.contains(Flags::VIDEO_CAPTURE) && caps.capabilities.contains(Flags::STREAMING);
    Some((caps.card, capture))
}

pub(crate) fn list() -> Vec<CameraInfo> {
    let mut cameras = Vec::new();
    for (n, path) in nodes() {
        match Device::with_path(&path) {
            Ok(dev) => match query(&dev) {
                Some((card, true)) => {
                    let name =
                        if card.is_empty() { sysfs(n, "name").unwrap_or_else(|| path.clone()) } else { card };
                    cameras.push(CameraInfo { name, id: path });
                }
                Some((_, false)) => {} // metadata node, output, codec...
                None => {
                    if let Some(name) = sysfs(n, "name") {
                        cameras.push(CameraInfo { name, id: path });
                    }
                }
            },
            // Not allowed to open it: listed when it is a camera's first node
            // (index 0; metadata nodes have 1), so that opening says why.
            Err(e) if matches!(e.raw_os_error(), Some(EACCES | EPERM)) => {
                if sysfs(n, "index").as_deref() == Some("0")
                    && let Some(name) = sysfs(n, "name")
                {
                    cameras.push(CameraInfo { name, id: path });
                }
            }
            Err(e) => tracing::debug!("{path} not listed: {e}"),
        }
    }
    cameras
}

/// The sizes to try of a stepwise/continuous range: the request fitted into
/// it, and its two ends.
fn stepwise_sizes(s: &v4l::framesize::Stepwise, req: Request) -> Vec<(u32, u32)> {
    let fit = |want: u32, min: u32, max: u32, step: u32| {
        let want = if want == 0 { max } else { want.clamp(min, max) };
        min + (want - min) / step.max(1) * step.max(1)
    };
    let mut sizes = vec![
        (
            fit(req.max_width, s.min_width, s.max_width, s.step_width),
            fit(req.max_height, s.min_height, s.max_height, s.step_height),
        ),
        (s.min_width, s.min_height),
        (s.max_width, s.max_height),
    ];
    sizes.dedup();
    sizes
}

/// The rates of one size, as (num, den) frames per second.
fn rates(dev: &Device, fourcc: FourCC, w: u32, h: u32, req: Request) -> Vec<(u32, u32)> {
    let mut rates = Vec::new();
    for interval in dev.enum_frameintervals(fourcc, w, h).unwrap_or_default() {
        match interval.interval {
            // An interval of n/d seconds is d/n frames per second.
            FrameIntervalEnum::Discrete(f) => rates.push((f.denominator, f.numerator)),
            FrameIntervalEnum::Stepwise(s) => {
                rates.push((s.min.denominator, s.min.numerator));
                rates.push((s.max.denominator, s.max.numerator));
                let (fast, slow) =
                    (frac(s.min.denominator, s.min.numerator), frac(s.max.denominator, s.max.numerator));
                let want = f64::from(req.fps);
                if req.fps > 0 && want <= fast && want >= slow {
                    rates.push((req.fps, 1));
                }
            }
        }
    }
    rates.retain(|&(num, den)| num > 0 && den > 0);
    if rates.is_empty() {
        // The driver lists no rate (some loopback devices): unknown.
        rates.push((0, 1));
    }
    rates
}

fn frac(num: u32, den: u32) -> f64 {
    if den == 0 { 0.0 } else { f64::from(num) / f64::from(den) }
}

/// Every mode of the device in a format this crate takes.
fn modes(dev: &Device, req: Request) -> Result<Vec<(Mode, [u8; 4])>, Error> {
    let formats = dev.enum_formats().map_err(|e| map_io(e, "formats"))?;
    let mut modes = Vec::new();
    for desc in formats {
        let fourcc = desc.fourcc.repr;
        let Some(rank) = rank(&fourcc) else { continue };
        for size in dev.enum_framesizes(desc.fourcc).unwrap_or_default() {
            let sizes = match size.size {
                FrameSizeEnum::Discrete(d) => vec![(d.width, d.height)],
                FrameSizeEnum::Stepwise(s) => stepwise_sizes(&s, req),
            };
            for (width, height) in sizes {
                if width < 2 || height < 2 {
                    continue;
                }
                for (fps_num, fps_den) in rates(dev, desc.fourcc, width, height, req) {
                    modes.push((Mode { width, height, fps_num, fps_den, rank }, fourcc));
                }
            }
        }
    }
    Ok(modes)
}

pub(crate) struct Camera {
    // Dropped first: streaming off, buffers unmapped; then the device closed.
    stream: Stream<'static>,
    _dev: Device,
    fourcc: [u8; 4],
    width: u32,
    height: u32,
    stride: usize,
    fps: u32,
}

// SAFETY: the stream's buffers are mappings of this device's memory, used only
// through `&mut self`; nothing is shared with another thread.
unsafe impl Send for Camera {}

impl Camera {
    pub fn open(camera: &CameraInfo, req: Request) -> Result<Camera, Error> {
        let dev = Device::with_path(&camera.id).map_err(|e| map_io(e, "open"))?;
        match query(&dev) {
            Some((_, true)) => {}
            _ => return Err(Error::NotFound),
        }
        let all = modes(&dev, req)?;
        let only: Vec<Mode> = all.iter().map(|(m, _)| *m).collect();
        let Some(i) = choose(&only, req) else {
            return Err(Error::Failed("no YUYV, NV12 or MJPEG mode".into()));
        };
        let (m, fourcc) = all[i];
        tracing::debug!(
            "camera {}: {} modes, chosen {} {}x{} {}/{}",
            camera.id,
            all.len(),
            String::from_utf8_lossy(&fourcc),
            m.width,
            m.height,
            m.fps_num,
            m.fps_den
        );

        let format = dev
            .set_format(&Format::new(m.width, m.height, FourCC::new(&fourcc)))
            .map_err(|e| map_io(e, "format"))?;
        if rank(&format.fourcc.repr).is_none() || format.width < 2 || format.height < 2 {
            return Err(Error::Failed(format!(
                "the driver gave {} {}x{}",
                String::from_utf8_lossy(&format.fourcc.repr),
                format.width,
                format.height
            )));
        }
        if m.fps_num > 0
            && let Err(e) = dev.set_params(&Parameters::new(Fraction::new(m.fps_den, m.fps_num)))
        {
            tracing::debug!("camera {}: rate not set: {e}", camera.id);
        }
        let fps = dev
            .params()
            .ok()
            .map(|p| frac(p.interval.denominator, p.interval.numerator).round() as u32)
            .filter(|&f| f > 0)
            .unwrap_or(m.fps_rounded());

        let mut stream =
            Stream::with_buffers(&dev, Type::VideoCapture, BUFFERS).map_err(|e| map_io(e, "buffers"))?;
        // Buffer 0 is queued by the first `next()` (it queues the previous
        // buffer before taking one); the others now, then streaming on.
        let mut queued = 0;
        for index in 1..BUFFERS as usize {
            match CaptureStream::queue(&mut stream, index) {
                Ok(()) => queued += 1,
                Err(e) if queued > 0 => {
                    tracing::debug!("camera {}: {queued} buffers ({e})", camera.id);
                    break;
                }
                Err(e) => return Err(map_io(e, "queue")),
            }
        }
        stream.start().map_err(|e| map_io(e, "stream on"))?;

        let stride = if format.stride > 0 { format.stride as usize } else { default_stride(&format) };
        Ok(Camera {
            stream,
            _dev: dev,
            fourcc: format.fourcc.repr,
            width: format.width,
            height: format.height,
            stride,
            fps,
        })
    }

    pub fn mode(&self) -> (u32, u32, u32) {
        (even(self.width), even(self.height), self.fps)
    }

    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ms = left.as_millis().min(i32::MAX as u128) as i32;
            // Waiting here, not in `next()`: after a timeout there the stream
            // would queue the same buffer twice.
            let ready = self.stream.handle().poll(POLLIN, ms).map_err(|e| map_io(e, "poll"))?;
            if ready == 0 {
                return Ok(None);
            }
            let (fourcc, w, h, stride) = (self.fourcc, self.width, self.height, self.stride);
            let (data, meta) = match self.stream.next() {
                Ok(v) => v,
                Err(e) if e.raw_os_error() == Some(EAGAIN) => continue,
                Err(e) => return Err(map_io(e, "dequeue")),
            };
            let capture_us = nuvira_proto::now_us();
            let used = (meta.bytesused as usize).min(data.len());
            if meta.flags.contains(BufferFlags::ERROR) || used == 0 {
                tracing::trace!("camera frame with an error flag or empty: skipped");
            } else {
                match convert(&fourcc, &data[..used], w, h, stride, capture_us) {
                    Ok(frame) => return Ok(Some(frame)),
                    Err(e) => tracing::debug!("camera frame skipped: {e}"),
                }
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
    }
}

fn default_stride(format: &Format) -> usize {
    match format.fourcc.repr {
        YUYV => format.width as usize * 2,
        _ => format.width as usize,
    }
}

/// One buffer of the camera → a BGRA frame.
fn convert(
    fourcc: &[u8; 4],
    data: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    capture_us: u64,
) -> Result<Frame, String> {
    let (w, h) = (even(width), even(height));
    let out_stride = w as usize * 4;
    match *fourcc {
        YUYV => {
            if h == 0 || data.len() < stride * (h as usize - 1) + w as usize * 2 {
                return Err(format!("short YUYV buffer: {} bytes", data.len()));
            }
            let mut out = vec![0u8; out_stride * h as usize];
            yuyv_to_bgra(data, stride, w, h, &mut out, out_stride);
            Ok(Frame { width: w, height: h, stride: out_stride, data: out, capture_us })
        }
        NV12 => {
            let uv_at = stride * height as usize;
            if h == 0 || data.len() < uv_at + stride * (h as usize / 2 - 1) + w as usize {
                return Err(format!("short NV12 buffer: {} bytes", data.len()));
            }
            let mut out = vec![0u8; out_stride * h as usize];
            nv12_to_bgra(data, stride, &data[uv_at..], stride, w, h, &mut out, out_stride);
            Ok(Frame { width: w, height: h, stride: out_stride, data: out, capture_us })
        }
        _ => {
            let (data, w, h) = jpeg_to_bgra(data)?;
            Ok(Frame { width: w, height: h, stride: w as usize * 4, data, capture_us })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping() {
        let e = |n| io::Error::from_raw_os_error(n);
        assert_eq!(map_io(e(EBUSY), "x"), Error::Busy);
        assert_eq!(map_io(e(EACCES), "x"), Error::Blocked);
        assert_eq!(map_io(e(EPERM), "x"), Error::Blocked);
        assert_eq!(map_io(e(ENODEV), "x"), Error::NotFound);
        assert_eq!(map_io(e(ENOENT), "x"), Error::NotFound);
        assert!(matches!(map_io(e(22), "x"), Error::Failed(_)));
    }

    #[test]
    fn stepwise_fit() {
        let s = v4l::framesize::Stepwise {
            min_width: 32,
            max_width: 1920,
            step_width: 8,
            min_height: 32,
            max_height: 1080,
            step_height: 8,
        };
        let req = Request { max_width: 1283, max_height: 721, fps: 15 };
        assert_eq!(stepwise_sizes(&s, req), vec![(1280, 720), (32, 32), (1920, 1080)]);
    }

    #[test]
    fn yuyv_buffer_with_odd_size() {
        // 3x3 YUYV (stride 8: 4 pixels' room) cropped to 2x2, all white.
        let data = [235u8, 128, 235, 128, 235, 128, 235, 128].repeat(3);
        let f = convert(&YUYV, &data, 3, 3, 8, 5).unwrap();
        assert_eq!((f.width, f.height, f.stride, f.capture_us), (2, 2, 8, 5));
        assert!(f.data.iter().all(|&b| b == 255));
        assert!(convert(&YUYV, &data[..10], 3, 3, 8, 5).is_err());
    }

    #[test]
    fn mjpeg_buffer() {
        let f = convert(&MJPG, include_bytes!("testdata/red-blue-17x9.jpg"), 17, 9, 0, 1).unwrap();
        assert_eq!((f.width, f.height, f.stride), (16, 8, 64));
    }

    /// Lists the cameras of this computer without opening a stream.
    #[test]
    fn list_does_not_fail() {
        for c in list() {
            assert!(c.id.starts_with("/dev/video"));
        }
    }
}
