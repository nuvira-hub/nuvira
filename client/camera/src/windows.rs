//! Windows: Media Foundation. The camera is opened by its symbolic link, the
//! native mode nearest to the request is selected on the device, and the source
//! reader (advanced video processing on) turns it into NV12 at that size (MJPEG
//! and YUY2 decoded by Windows); NV12 → BGRA here.
//!
//! `ReadSample` blocks with no timeout, so the reader runs in its own thread
//! (COM MTA) and hands frames over through a `Slot`; dropping the camera shuts
//! the media source down, which ends a `ReadSample` that waits (a covered
//! camera that sends nothing).

use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, PWSTR};

use crate::convert::{even, nv12_to_bgra};
use crate::mode::{Mode, choose};
use crate::slot::Slot;
use crate::{CameraInfo, Error, Frame, Request};

const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// How long `open` waits for the first frame (or the error of a busy camera).
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(5);

// Win32 errors as HRESULTs (HRESULT_FROM_WIN32).
const SHARING_VIOLATION: HRESULT = HRESULT(0x8007_0020_u32 as i32);
const BUSY: HRESULT = HRESULT(0x8007_00AA_u32 as i32);
const FILE_NOT_FOUND: HRESULT = HRESULT(0x8007_0002_u32 as i32);
const DEVICE_NOT_CONNECTED: HRESULT = HRESULT(0x8007_048F_u32 as i32);
const DEVICE_REMOVED: HRESULT = HRESULT(0x8007_0651_u32 as i32);
const NO_SUCH_DEVICE: HRESULT = HRESULT(0x8007_01B1_u32 as i32);

/// Media Foundation errors → the crate's errors.
fn map_hr(hr: HRESULT, what: &str) -> Error {
    match hr {
        E_ACCESSDENIED => Error::Blocked,
        MF_E_HW_MFT_FAILED_START_STREAMING
        | MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED
        | SHARING_VIOLATION
        | BUSY => Error::Busy,
        MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED
        | FILE_NOT_FOUND
        | DEVICE_NOT_CONNECTED
        | DEVICE_REMOVED
        | NO_SUCH_DEVICE => Error::NotFound,
        _ => Error::Failed(format!("{what}: 0x{:08X} {}", hr.0 as u32, hr.message().trim())),
    }
}

fn mf_err(what: &'static str) -> impl Fn(windows::core::Error) -> Error {
    move |e| map_hr(e.code(), what)
}

/// COM on this thread (MTA; a thread already STA keeps it, Media Foundation's
/// objects are free-threaded), then Media Foundation once per process.
fn startup() -> Result<(), Error> {
    static STARTED: OnceLock<Result<(), HRESULT>> = OnceLock::new();
    // SAFETY: plain COM initialisation of the calling thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // SAFETY: MFStartup has no preconditions; never paired with MFShutdown
    // (other users of the process may rely on it).
    let started =
        STARTED.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.code()));
    started.map_err(|hr| map_hr(hr, "MFStartup"))
}

fn attributes(count: u32) -> windows::core::Result<IMFAttributes> {
    let mut attrs = None;
    // SAFETY: out pointer to a local.
    unsafe { MFCreateAttributes(&mut attrs, count)? };
    attrs.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
}

fn string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut value = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: out pointers to locals; the string is freed below.
    unsafe {
        attrs.GetAllocatedString(key, &mut value, &mut len).ok()?;
        let s = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as *const _));
        s
    }
}

pub(crate) fn list() -> Vec<CameraInfo> {
    match enumerate() {
        Ok(cameras) => cameras,
        Err(e) => {
            tracing::warn!("cameras not listed: {e}");
            Vec::new()
        }
    }
}

fn enumerate() -> Result<Vec<CameraInfo>, Error> {
    startup()?;
    let attrs = attributes(1).map_err(mf_err("attributes"))?;
    let mut array: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: the array MFEnumDeviceSources allocates is read once (each
    // element moved out, so released when dropped) and freed.
    unsafe {
        attrs
            .SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
            .map_err(mf_err("attributes"))?;
        MFEnumDeviceSources(&attrs, &mut array, &mut count).map_err(mf_err("MFEnumDeviceSources"))?;
        let mut cameras = Vec::new();
        if !array.is_null() {
            for i in 0..count as usize {
                let Some(activate) = std::ptr::read(array.add(i)) else { continue };
                let name = string(&activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
                let link = string(&activate, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);
                if let Some(id) = link {
                    cameras.push(CameraInfo { name: name.unwrap_or_else(|| "Camera".into()), id });
                }
            }
            CoTaskMemFree(Some(array as *const _));
        }
        Ok(cameras)
    }
}

/// The media source, shut down from the thread that drops the camera (Media
/// Foundation's objects are free-threaded).
struct Source(IMFMediaSource);
// SAFETY: see above; only `Shutdown` is called from the other thread.
unsafe impl Send for Source {}

impl Source {
    fn shutdown(&self) {
        // SAFETY: free-threaded object.
        let _ = unsafe { self.0.Shutdown() };
    }
}

pub(crate) struct Camera {
    slot: Arc<Slot>,
    stop: Arc<AtomicBool>,
    source: Option<Source>,
    mode: (u32, u32, u32),
    thread: Option<JoinHandle<()>>,
    ended: mpsc::Receiver<()>,
}

struct Setup {
    source: Source,
    mode: (u32, u32, u32),
}

impl Camera {
    pub fn open(camera: &CameraInfo, req: Request) -> Result<Camera, Error> {
        let slot = Arc::new(Slot::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (setup_tx, setup_rx) = mpsc::channel();
        let (ended_tx, ended) = mpsc::channel::<()>();
        let id = camera.id.clone();
        let (s, st) = (slot.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("camera".into())
            .spawn(move || {
                let _ended = ended_tx;
                reader_thread(&id, req, setup_tx, &s, &st);
            })
            .map_err(|e| Error::Failed(format!("camera thread: {e}")))?;
        let setup = match setup_rx.recv() {
            Ok(Ok(setup)) => setup,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(Error::Failed("camera thread ended".into()));
            }
        };
        let camera =
            Camera { slot, stop, source: Some(setup.source), mode: setup.mode, thread: Some(thread), ended };
        // A busy camera fails at the start of the stream: tell it now.
        camera.slot.wait_started(FIRST_FRAME_WAIT)?;
        Ok(camera)
    }

    pub fn mode(&self) -> (u32, u32, u32) {
        self.mode
    }

    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame>, Error> {
        self.slot.take(timeout)
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Shutting the source down ends a waiting ReadSample. It can itself
        // wait for long: an antivirus that asks the person whether this program
        // may use the camera (ESET's webcam protection) holds the camera's
        // requests until the answer. So in a thread of its own, and the caller
        // goes on.
        if let Some(source) = self.source.take() {
            let _ = std::thread::Builder::new().name("camera-stop".into()).spawn(move || {
                source.shutdown();
            });
        }
        if let Some(thread) = self.thread.take() {
            match self.ended.recv_timeout(Duration::from_secs(3)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    tracing::warn!("camera thread still running: left behind")
                }
                _ => {
                    let _ = thread.join();
                }
            }
        }
    }
}

/// The camera's thread: opens and configures the reader, reports the result
/// through `setup`, then reads frames until stopped or an error.
fn reader_thread(
    id: &str,
    req: Request,
    setup: mpsc::Sender<Result<Setup, Error>>,
    slot: &Slot,
    stop: &AtomicBool,
) {
    let opened = startup().and_then(|()| open_reader(id, req));
    let (reader, source, mode, mut layout) = match opened {
        Ok(v) => v,
        Err(e) => {
            let _ = setup.send(Err(e));
            return;
        }
    };
    if setup.send(Ok(Setup { source: Source(source), mode })).is_err() {
        return;
    }
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let mut flags = 0u32;
        let mut sample: Option<IMFSample> = None;
        let asked = std::time::Instant::now();
        // SAFETY: out pointers to locals.
        let read =
            unsafe { reader.ReadSample(VIDEO_STREAM, 0, None, Some(&mut flags), None, Some(&mut sample)) };
        tracing::trace!(
            "ReadSample after {:?}: {:?}, flags 0x{flags:X}, sample {}",
            asked.elapsed(),
            read.as_ref().map_err(|e| e.code()),
            sample.is_some()
        );
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if let Err(e) = read {
            slot.fail(map_hr(e.code(), "ReadSample"));
            break;
        }
        let flags = MF_SOURCE_READER_FLAG(flags as i32);
        if flags.0 & MF_SOURCE_READERF_ERROR.0 != 0 {
            slot.fail(Error::Failed("ReadSample: stream error".into()));
            break;
        }
        if flags.0 & MF_SOURCE_READERF_ENDOFSTREAM.0 != 0 {
            slot.fail(Error::NotFound);
            break;
        }
        if flags.0 & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 != 0 {
            // SAFETY: plain call.
            match unsafe { reader.GetCurrentMediaType(VIDEO_STREAM) } {
                Ok(t) => layout = Layout::of(&t),
                Err(e) => {
                    slot.fail(map_hr(e.code(), "GetCurrentMediaType"));
                    break;
                }
            }
        }
        if let Some(sample) = sample {
            match to_frame(&sample, layout) {
                Ok(frame) => slot.put(frame),
                Err(e) => tracing::debug!("camera frame skipped: {e}"),
            }
        }
    }
}

/// Size and default stride of the NV12 output.
#[derive(Clone, Copy, Debug)]
struct Layout {
    width: u32,
    height: u32,
    stride: usize,
}

impl Layout {
    fn of(t: &IMFMediaType) -> Layout {
        let (width, height) = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.map(split).unwrap_or((0, 0));
        let stride = unsafe { t.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .ok()
            .map(|s| s as i32)
            .filter(|s| *s > 0)
            .map(|s| s as usize)
            .unwrap_or(width as usize);
        Layout { width, height, stride }
    }
}

/// A packed (high, low) pair: frame size (width, height), rate (num, den).
fn split(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Preference of the camera's own formats (all become NV12).
fn rank(subtype: &GUID) -> u8 {
    match *subtype {
        s if s == MFVideoFormat_NV12 => 0,
        s if s == MFVideoFormat_YUY2 => 1,
        s if s == MFVideoFormat_MJPG => 2,
        s if s == MFVideoFormat_H264 => 4,
        _ => 3,
    }
}

fn fourcc(subtype: &GUID) -> String {
    subtype.data1.to_le_bytes().iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect()
}

type Configured = (IMFSourceReader, (u32, u32, u32), Layout);
type Opened = (IMFSourceReader, IMFMediaSource, (u32, u32, u32), Layout);

fn open_reader(id: &str, req: Request) -> Result<Opened, Error> {
    // SAFETY: Media Foundation calls with locals; the HSTRING outlives SetString.
    unsafe {
        let attrs = attributes(2).map_err(mf_err("attributes"))?;
        attrs
            .SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
            .map_err(mf_err("attributes"))?;
        let link = HSTRING::from(id);
        attrs
            .SetString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, PCWSTR(link.as_ptr()))
            .map_err(mf_err("attributes"))?;
        let source = MFCreateDeviceSource(&attrs).map_err(mf_err("MFCreateDeviceSource"))?;

        let configured = configure(&source, req);
        if configured.is_err() {
            let _ = source.Shutdown();
        }
        let (reader, mode, layout) = configured?;
        Ok((reader, source, mode, layout))
    }
}

unsafe fn configure(source: &IMFMediaSource, req: Request) -> Result<Configured, Error> {
    unsafe {
        let rattrs = attributes(1).map_err(mf_err("attributes"))?;
        rattrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
            .map_err(mf_err("attributes"))?;
        let reader = MFCreateSourceReaderFromMediaSource(source, &rattrs).map_err(mf_err("source reader"))?;

        // The camera's own modes.
        let mut natives = Vec::new();
        let mut modes = Vec::new();
        for i in 0.. {
            let t = match reader.GetNativeMediaType(VIDEO_STREAM, i) {
                Ok(t) => t,
                Err(e) if e.code() == MF_E_NO_MORE_TYPES => break,
                Err(e) => return Err(map_hr(e.code(), "GetNativeMediaType")),
            };
            let (Ok(size), Ok(subtype)) = (t.GetUINT64(&MF_MT_FRAME_SIZE), t.GetGUID(&MF_MT_SUBTYPE)) else {
                continue;
            };
            let (width, height) = split(size);
            let (fps_num, fps_den) = t.GetUINT64(&MF_MT_FRAME_RATE).map(split).unwrap_or((0, 1));
            if width < 2 || height < 2 {
                continue;
            }
            modes.push(Mode { width, height, fps_num, fps_den, rank: rank(&subtype) });
            tracing::trace!("camera mode {i}: {} {width}x{height} {fps_num}/{fps_den}", fourcc(&subtype));
            natives.push(t);
        }
        let Some(chosen) = choose(&modes, req) else {
            return Err(Error::Failed("the camera offers no video mode".into()));
        };
        let m = modes[chosen];
        reader.SetCurrentMediaType(VIDEO_STREAM, None, &natives[chosen]).map_err(mf_err("native mode"))?;

        let out = MFCreateMediaType().map_err(mf_err("media type"))?;
        let set = || -> windows::core::Result<()> {
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(m.width, m.height))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(m.fps_num, m.fps_den))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            Ok(())
        };
        set().map_err(mf_err("media type"))?;
        reader.SetCurrentMediaType(VIDEO_STREAM, None, &out).map_err(mf_err("NV12 output"))?;

        let current = reader.GetCurrentMediaType(VIDEO_STREAM).map_err(mf_err("GetCurrentMediaType"))?;
        let layout = Layout::of(&current);
        // What the device really runs (the reader may have renegotiated).
        let native =
            reader.GetNativeMediaType(VIDEO_STREAM, MF_SOURCE_READER_CURRENT_TYPE_INDEX.0 as u32).ok();
        let (num, den) = native
            .as_ref()
            .and_then(|t| t.GetUINT64(&MF_MT_FRAME_RATE).ok())
            .map(split)
            .unwrap_or((m.fps_num, m.fps_den));
        let real = Mode { width: layout.width, height: layout.height, fps_num: num, fps_den: den, rank: 0 };
        if let Some(t) = &native {
            let sub = t.GetGUID(&MF_MT_SUBTYPE).map(|g| fourcc(&g)).unwrap_or_default();
            let (nw, nh) = t.GetUINT64(&MF_MT_FRAME_SIZE).map(split).unwrap_or((0, 0));
            tracing::debug!(
                "camera native mode {sub} {nw}x{nh} {num}/{den}, NV12 out {}x{}",
                layout.width,
                layout.height
            );
        }
        if layout.width < 2 || layout.height < 2 {
            return Err(Error::Failed("NV12 output without a size".into()));
        }
        Ok((reader, (even(layout.width), even(layout.height), real.fps_rounded()), layout))
    }
}

/// One NV12 sample → a BGRA frame.
fn to_frame(sample: &IMFSample, layout: Layout) -> Result<Frame, String> {
    let capture_us = nuvira_proto::now_us();
    // SAFETY: the buffer is locked while read and unlocked after.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
        if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
            let (mut scan0, mut pitch, mut start, mut len) = (null_mut(), 0i32, null_mut(), 0u32);
            b2.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut scan0, &mut pitch, &mut start, &mut len)
                .map_err(|e| e.to_string())?;
            let available = (len as usize).saturating_sub(scan0.offset_from(start).max(0) as usize);
            let result = if pitch > 0 {
                nv12_frame(std::slice::from_raw_parts(scan0, available), pitch as usize, layout, capture_us)
            } else {
                Err(format!("unexpected pitch {pitch}"))
            };
            let _ = b2.Unlock2D();
            result
        } else {
            let (mut data, mut len) = (null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut len)).map_err(|e| e.to_string())?;
            let result =
                nv12_frame(std::slice::from_raw_parts(data, len as usize), layout.stride, layout, capture_us);
            let _ = buffer.Unlock();
            result
        }
    }
}

/// Rows of the Y plane before the UV plane: the height, or the height rounded
/// up to 16 when the buffer is exactly that large (decoders' padded surfaces).
fn y_rows(len: usize, pitch: usize, height: usize) -> usize {
    let padded = height.div_ceil(16) * 16;
    if padded != height && len == pitch * padded * 3 / 2 { padded } else { height }
}

fn nv12_frame(data: &[u8], pitch: usize, layout: Layout, capture_us: u64) -> Result<Frame, String> {
    let (w, h) = (even(layout.width), even(layout.height));
    let rows = y_rows(data.len(), pitch, layout.height as usize);
    let need = pitch * rows + pitch * (h as usize / 2 - 1) + w as usize;
    if w == 0 || h == 0 || pitch < w as usize || data.len() < need {
        return Err(format!(
            "short NV12 buffer: {} bytes, pitch {pitch}, {}x{}",
            data.len(),
            layout.width,
            layout.height
        ));
    }
    let stride = w as usize * 4;
    let mut out = vec![0u8; stride * h as usize];
    nv12_to_bgra(data, pitch, &data[pitch * rows..], pitch, w, h, &mut out, stride);
    Ok(Frame { width: w, height: h, stride, data: out, capture_us })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping() {
        assert_eq!(map_hr(E_ACCESSDENIED, "x"), Error::Blocked);
        assert_eq!(map_hr(MF_E_HW_MFT_FAILED_START_STREAMING, "x"), Error::Busy);
        assert_eq!(map_hr(MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED, "x"), Error::Busy);
        assert_eq!(map_hr(SHARING_VIOLATION, "x"), Error::Busy);
        assert_eq!(map_hr(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED, "x"), Error::NotFound);
        assert!(matches!(map_hr(MF_E_INVALIDREQUEST, "x"), Error::Failed(_)));
    }

    #[test]
    fn packed_pairs() {
        assert_eq!(split(pack(1280, 720)), (1280, 720));
        assert_eq!(fourcc(&MFVideoFormat_YUY2), "YUY2");
        assert_eq!(fourcc(&MFVideoFormat_MJPG), "MJPG");
    }

    #[test]
    fn padded_nv12_rows() {
        // 1920x1080 in a 1088-row surface.
        assert_eq!(y_rows(1920 * 1088 * 3 / 2, 1920, 1080), 1088);
        assert_eq!(y_rows(1920 * 1080 * 3 / 2, 1920, 1080), 1080);
        assert_eq!(y_rows(640 * 480 * 3 / 2, 640, 480), 480);
    }

    #[test]
    fn nv12_frame_from_a_buffer() {
        let layout = Layout { width: 4, height: 2, stride: 4 };
        let mut data = vec![235u8; 8];
        data.extend_from_slice(&[128, 128, 128, 128]);
        let f = nv12_frame(&data, 4, layout, 7).unwrap();
        assert_eq!((f.width, f.height, f.stride, f.capture_us), (4, 2, 16, 7));
        assert!(f.data.iter().all(|&b| b == 255));
        assert!(nv12_frame(&data[..10], 4, layout, 7).is_err());
    }

    /// Lists the cameras of this computer without opening any.
    #[test]
    fn list_does_not_fail() {
        for c in list() {
            assert!(!c.id.is_empty());
        }
    }
}
