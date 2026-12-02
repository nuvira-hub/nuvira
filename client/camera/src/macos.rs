//! macOS: AVFoundation. `AVCaptureSession` with the camera's input and an
//! `AVCaptureVideoDataOutput` giving BGRA (`kCVPixelFormatType_32BGRA`); the
//! format nearest to the request is set as the device's active format. Frames
//! arrive on a dispatch queue in the delegate and are handed over through a
//! `Slot`.
//!
//! The first use asks the person (macOS's own prompt, `NSCameraUsageDescription`
//! of the bundle); "not determined" waits up to 60 s for the answer.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceFormat, AVCaptureDeviceInput,
    AVCaptureOutput, AVCaptureSession, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeVideo,
};
use objc2_core_media::{CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSDictionary, NSError, NSNumber, NSString};

use crate::convert::{copy_bgra, even};
use crate::mode::{Mode, choose};
use crate::slot::Slot;
use crate::{CameraInfo, Error, Frame, Request};

/// How long `open` waits for the person's answer to macOS's prompt.
const PERMISSION_WAIT: Duration = Duration::from_secs(60);
/// How long `open` waits for the first frame.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(5);

// AVError codes.
const DEVICE_ALREADY_USED: isize = -11804;
const DEVICE_NOT_CONNECTED: isize = -11814;
const DEVICE_IN_USE: isize = -11815;
const NOT_AUTHORIZED: isize = -11852;

fn map_ns_error(e: &NSError, what: &str) -> Error {
    match e.code() {
        NOT_AUTHORIZED => Error::Blocked,
        DEVICE_ALREADY_USED | DEVICE_IN_USE => Error::Busy,
        DEVICE_NOT_CONNECTED => Error::NotFound,
        code => Error::Failed(format!("{what}: {} ({code})", e.localizedDescription())),
    }
}

fn video() -> &'static NSString {
    // SAFETY: a constant of AVFoundation, present on every supported macOS.
    unsafe { AVMediaTypeVideo }.expect("AVMediaTypeVideo")
}

pub(crate) fn list() -> Vec<CameraInfo> {
    // SAFETY: plain AVFoundation class methods.
    unsafe {
        // `devicesWithMediaType:` covers built-in, external (UVC) and virtual
        // cameras on every macOS this app runs on (13+), where the discovery
        // session's "external" type exists only from 14.
        #[allow(deprecated)]
        let devices = AVCaptureDevice::devicesWithMediaType(video());
        let default_id =
            AVCaptureDevice::defaultDeviceWithMediaType(video()).map(|d| d.uniqueID().to_string());
        let mut cameras: Vec<CameraInfo> = devices
            .iter()
            .map(|d| CameraInfo { name: d.localizedName().to_string(), id: d.uniqueID().to_string() })
            .collect();
        if let Some(default_id) = default_id
            && let Some(i) = cameras.iter().position(|c| c.id == default_id)
        {
            let default = cameras.remove(i);
            cameras.insert(0, default);
        }
        cameras
    }
}

/// The person's permission for the camera, asking when not decided yet.
fn authorize() -> Result<(), Error> {
    // SAFETY: plain AVFoundation class methods; the block only sends on a channel.
    unsafe {
        let status = AVCaptureDevice::authorizationStatusForMediaType(video());
        if status == AVAuthorizationStatus::Authorized {
            return Ok(());
        }
        if status == AVAuthorizationStatus::Denied || status == AVAuthorizationStatus::Restricted {
            return Err(Error::Blocked);
        }
        let (tx, rx) = mpsc::channel();
        let block = RcBlock::new(move |granted: Bool| {
            let _ = tx.send(granted.as_bool());
        });
        AVCaptureDevice::requestAccessForMediaType_completionHandler(video(), &block);
        match rx.recv_timeout(PERMISSION_WAIT) {
            Ok(true) => Ok(()),
            _ => Err(Error::Blocked),
        }
    }
}

struct Ivars {
    slot: Arc<Slot>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NuviraCameraFrames"]
    #[ivars = Ivars]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Delegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            match to_frame(sample) {
                Ok(frame) => self.ivars().slot.put(frame),
                Err(e) => tracing::debug!("camera frame skipped: {e}"),
            }
        }
    }
);

impl Delegate {
    fn new(slot: Arc<Slot>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars { slot });
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

/// One BGRA sample buffer → a frame (cropped to even sizes, padding dropped).
fn to_frame(sample: &CMSampleBuffer) -> Result<Frame, String> {
    let capture_us = nuvira_proto::now_us();
    // SAFETY: the pixel buffer is locked (read-only) while its memory is read.
    unsafe {
        let pixels = sample.image_buffer().ok_or("no image buffer")?;
        let format = CVPixelBufferGetPixelFormatType(&pixels);
        if format != kCVPixelFormatType_32BGRA {
            return Err(format!("pixel format 0x{format:08X}"));
        }
        if CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return Err("CVPixelBufferLockBaseAddress failed".into());
        }
        let (w, h) = (CVPixelBufferGetWidth(&pixels), CVPixelBufferGetHeight(&pixels));
        let stride = CVPixelBufferGetBytesPerRow(&pixels);
        let base = CVPixelBufferGetBaseAddress(&pixels) as *const u8;
        let result = if base.is_null() || w < 2 || h < 2 || stride < w * 4 {
            Err(format!("unexpected buffer {w}x{h}, {stride} bytes per row"))
        } else {
            let (ew, eh) = (even(w as u32), even(h as u32));
            let data = std::slice::from_raw_parts(base, stride * h);
            Ok(Frame {
                width: ew,
                height: eh,
                stride: ew as usize * 4,
                data: copy_bgra(data, stride, ew, eh),
                capture_us,
            })
        };
        CVPixelBufferUnlockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly);
        result
    }
}

/// The modes of the device's formats: each frame rate range gives its fastest
/// and slowest rate, and the requested one when inside, each with the frame
/// duration to set. The fastest and slowest take the range's own durations:
/// AVFoundation throws (an Objective-C exception, which aborts the process) for
/// a duration outside the range, and a rate rounded to milliseconds is (30 fps
/// as 33 ms is 30.3 fps, above a range that ends at 30).
fn modes(device: &AVCaptureDevice, req: Request) -> Vec<(Mode, Retained<AVCaptureDeviceFormat>, CMTime)> {
    let mut modes = Vec::new();
    // SAFETY: plain AVFoundation getters.
    unsafe {
        for format in device.formats().iter() {
            let dims = CMVideoFormatDescriptionGetDimensions(&format.formatDescription());
            let (width, height) = (dims.width.max(0) as u32, dims.height.max(0) as u32);
            if width < 2 || height < 2 {
                continue;
            }
            for range in format.videoSupportedFrameRateRanges().iter() {
                let (min, max) = (range.minFrameRate(), range.maxFrameRate());
                let mut rates = vec![(max, range.minFrameDuration()), (min, range.maxFrameDuration())];
                let want = f64::from(req.fps);
                if req.fps > 0 && want > min && want < max {
                    // Strictly inside the range: 1000 / (fps × 1000) s is exactly 1 / fps.
                    rates.push((want, CMTime::new(1000, req.fps as i32 * 1000)));
                }
                for (rate, duration) in rates {
                    if rate <= 0.0 {
                        continue;
                    }
                    let mode = Mode {
                        width,
                        height,
                        fps_num: (rate * 1000.0).round() as u32,
                        fps_den: 1000,
                        rank: 0,
                    };
                    modes.push((mode, format.clone(), duration));
                }
            }
        }
    }
    modes
}

/// The objects of a running capture; AVFoundation's are thread-safe for what
/// is used here (stop, delegate removal, state getters).
pub(crate) struct Camera {
    slot: Arc<Slot>,
    session: Retained<AVCaptureSession>,
    device: Retained<AVCaptureDevice>,
    output: Retained<AVCaptureVideoDataOutput>,
    _delegate: Retained<Delegate>,
    _queue: DispatchRetained<DispatchQueue>,
    mode: (u32, u32, u32),
}

// SAFETY: see above.
unsafe impl Send for Camera {}

impl Camera {
    pub fn open(camera: &CameraInfo, req: Request) -> Result<Camera, Error> {
        authorize()?;
        // SAFETY: AVFoundation calls in the documented order; the delegate and
        // the queue are kept alive by the camera.
        unsafe {
            let device = AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(&camera.id))
                .ok_or(Error::NotFound)?;
            if !device.isConnected() {
                return Err(Error::NotFound);
            }
            if device.isInUseByAnotherApplication() {
                return Err(Error::Busy);
            }
            let all = modes(&device, req);
            let only: Vec<Mode> = all.iter().map(|(m, _, _)| *m).collect();
            let Some(i) = choose(&only, req) else {
                return Err(Error::Failed("the camera offers no video format".into()));
            };
            let (m, format, duration) = &all[i];

            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device)
                .map_err(|e| map_ns_error(&e, "camera input"))?;
            let session = AVCaptureSession::new();
            session.beginConfiguration();
            if !session.canAddInput(&input) {
                session.commitConfiguration();
                return Err(Error::Busy);
            }
            session.addInput(&input);

            let output = AVCaptureVideoDataOutput::new();
            let key: &NSString = &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString);
            let value = NSNumber::numberWithUnsignedInt(kCVPixelFormatType_32BGRA);
            let value: &AnyObject = value.as_ref();
            let settings = NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[value]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let slot = Arc::new(Slot::default());
            let delegate = Delegate::new(slot.clone());
            let queue = DispatchQueue::new("hub.nuvira.camera", None);
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));
            if !session.canAddOutput(&output) {
                session.commitConfiguration();
                return Err(Error::Failed("the BGRA output cannot be added".into()));
            }
            session.addOutput(&output);
            session.commitConfiguration();

            // The format is set after the input joined the session and kept
            // locked until it runs (otherwise the session preset replaces it).
            let locked = device.lockForConfiguration();
            if let Err(e) = &locked {
                tracing::debug!(
                    "camera {}: not locked for configuration: {}",
                    camera.id,
                    e.localizedDescription()
                );
            } else {
                device.setActiveFormat(format);
                device.setActiveVideoMinFrameDuration(*duration);
                device.setActiveVideoMaxFrameDuration(*duration);
            }
            session.startRunning();
            if locked.is_ok() {
                device.unlockForConfiguration();
            }
            if !session.isRunning() {
                output.setSampleBufferDelegate_queue(None, None);
                return Err(if device.isInUseByAnotherApplication() {
                    Error::Busy
                } else {
                    Error::Failed("the capture session did not start".into())
                });
            }

            let dims = CMVideoFormatDescriptionGetDimensions(&device.activeFormat().formatDescription());
            let mode = (even(dims.width.max(0) as u32), even(dims.height.max(0) as u32), m.fps_rounded());
            let camera = Camera { slot, session, device, output, _delegate: delegate, _queue: queue, mode };
            camera.slot.wait_started(FIRST_FRAME_WAIT)?;
            Ok(camera)
        }
    }

    pub fn mode(&self) -> (u32, u32, u32) {
        self.mode
    }

    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, Error> {
        let frame = self.slot.take(timeout)?;
        if frame.is_none() {
            // SAFETY: plain getters.
            unsafe {
                if !self.device.isConnected() {
                    return Err(Error::NotFound);
                }
                if !self.session.isRunning() && self.device.isInUseByAnotherApplication() {
                    return Err(Error::Busy);
                }
            }
        }
        Ok(frame)
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: stopping and detaching the delegate (no more callbacks after).
        unsafe {
            self.session.stopRunning();
            self.output.setSampleBufferDelegate_queue(None, None);
        }
    }
}
