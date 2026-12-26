//! H.264 with the graphics card's hardware encoder through Media Foundation
//! (Intel Quick Sync, NVIDIA NVENC, AMD AMF: each registers its own MFT).
//!
//! Hardware MFTs are asynchronous: they signal with events when they accept an
//! input (`METransformNeedInput`) and when they have an output (`METransformHaveOutput`).
//! A dedicated thread reads the events and passes them to `encode` through a channel,
//! so waiting for the output has a time limit and cannot hang.
//!
//! The image comes either from RAM (converted to NV12 on the CPU) or as a D3D11
//! texture already on the GPU (see [`crate::gpu`]), without copies.
//!
//! While a session is open the system timer runs at 1 ms ([`FineTimer`]): Quick Sync
//! waits for timer ticks, and with the default 15.6 ms tick it took a frame only
//! every ~31 ms (32 fps at most, whatever the resolution; 93 fps with 1 ms, and
//! 8.9 instead of 15.6 ms per frame).

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tracing::{debug, info, warn};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Interface, PWSTR};

use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling,
    SetProcessInformation,
};

use crate::gpu::{GpuDevice, GpuTexture, Nv12Converter, TextureReader};
use crate::{
    BgraImage, EncodedFrame, EncoderSettings, LTR_SLOTS, OpenH264Encoder, SizeLimit, VideoEncoder, convert,
};

/// Maximum wait for a frame's output before returning `None`
/// (the frame will come out at the next call).
const OUTPUT_TIMEOUT: Duration = Duration::from_millis(100);
/// Maximum wait for the encoder to accept a new frame.
const INPUT_TIMEOUT: Duration = Duration::from_secs(2);
/// Times a picture refused with MF_E_NOTACCEPTING is given again, at the MFT's
/// next requests, before its session is closed and a new one opened.
const NOT_ACCEPTING_RETRIES: u32 = 3;
/// The longest the warm-up's session waits for the MFT's next request before
/// being kept ([`park_warm`]).
const PARK_IDLE_WAIT: Duration = Duration::from_millis(200);

/// Areas tried, in order, when a picture is refused again after a side step
/// ([`SIDE_STEPS`]): the limit's area goes to the first of these smaller than the
/// refused picture (PC-LABORATORIO's HD 2500 refuses 2560x1440 and takes
/// 1920x1080). Opening a session costs about a second on Quick Sync, so the steps
/// are few.
const SIZE_STEPS: [(u32, u32); 6] =
    [(3840, 2160), (2560, 1600), (1920, 1200), (1920, 1080), (1600, 900), (1280, 720)];

/// Longer sides tried first, in order, when the encoder refuses a size: only the
/// sides over the refused one shrink, the aspect is kept. Steps by area alone made a
/// wide picture much smaller than needed: Quick Sync refused 5120x1440 and got
/// 2560x720, though it takes 4096x1152 (6144x1080 became 2560x450; NUC, 2026-12-15).
const SIDE_STEPS: [u32; 6] = [4096, 3840, 2560, 1920, 1600, 1280];

/// Sessions that fail to open in a row (other than a size refusal with a step
/// left) before the encoder goes over to OpenH264 for good: it was re-opened at
/// every frame before, with no picture and a second of work each time (VID-2).
const OPEN_FAILURES: u32 = 3;

/// How a refusal lowered the limit ([`lower_limit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The longer side below the refused one ([`SIDE_STEPS`]).
    Side,
    /// The area below the refused picture's ([`SIZE_STEPS`]), the sides kept.
    Area,
}

/// The limit after the encoder refused a `refused` picture with limit `current`,
/// and how it was lowered. First the longer side goes below the refused one (the
/// next [`SIDE_STEPS`] entry, the rest of the limit kept); when the picture made
/// under such a limit is refused again (`last` is [`Step::Side`]), the area goes
/// below the refused one (that of the next [`SIZE_STEPS`] entry smaller than both,
/// the sides kept: the aspect stays), and then the sides again. `None` when there
/// is no smaller step either way.
fn lower_limit(current: SizeLimit, refused: (u32, u32), last: Option<Step>) -> Option<(SizeLimit, Step)> {
    let long = refused.0.max(refused.1);
    let area = u64::from(refused.0) * u64::from(refused.1);
    let by_side = || {
        SIDE_STEPS.iter().find(|&&side| side < long && side < current.long_side).map(|&side| {
            let limit = SizeLimit { long_side: side, short_side: current.short_side.min(side), ..current };
            (limit, Step::Side)
        })
    };
    let by_area = || {
        SIZE_STEPS
            .iter()
            .map(|&(long, short)| SizeLimit::sides(long, short))
            .find(|step| step.area < area && step.area < current.area)
            .map(|step| {
                let limit = SizeLimit {
                    area: step.area,
                    macroblocks: step.macroblocks.min(current.macroblocks),
                    ..current
                };
                (limit, Step::Area)
            })
    };
    match last {
        Some(Step::Side) => by_area().or_else(by_side),
        _ => by_side().or_else(by_area),
    }
}

/// MF_E_UNSUPPORTED_D3D_TYPE: NVIDIA's MFT answers this, not
/// MF_E_INVALIDMEDIATYPE, to a size beyond its limit (4112x2160, PC-RTX).
const MF_E_UNSUPPORTED_D3D_TYPE: windows::core::HRESULT = windows::core::HRESULT(0xC00D6D76_u32 as i32);

/// Did Media Foundation refuse the media types (MF_E_INVALIDMEDIATYPE or
/// MF_E_UNSUPPORTED_D3D_TYPE, what hardware MFTs answer to a size beyond their limit)?
fn types_refused(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<windows::core::Error>())
        .any(|e| e.code() == MF_E_INVALIDMEDIATYPE || e.code() == MF_E_UNSUPPORTED_D3D_TYPE)
}

pub(crate) fn startup() -> Result<()> {
    static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| e.to_string()))
        .clone()
        .map_err(|e| anyhow!("MFStartup: {e}"))
}

/// System timer at 1 ms while it lives (one per encoder session, so not outside sessions:
/// a finer timer costs some power).
struct FineTimer;

impl FineTimer {
    fn new() -> Self {
        static OPT_OUT: OnceLock<()> = OnceLock::new();
        OPT_OUT.get_or_init(|| {
            // Windows 11 may ignore the request for processes without visible windows
            // (the agent as a service): the process asks to be exempt.
            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
                StateMask: 0,
            };
            if let Err(e) = unsafe {
                SetProcessInformation(
                    GetCurrentProcess(),
                    ProcessPowerThrottling,
                    (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
                    size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                )
            } {
                debug!("timer resolution exemption not available: {e}");
            }
        });
        let result = unsafe { timeBeginPeriod(1) };
        if result != 0 {
            warn!("1 ms timer not available ({result}): the hardware encoder will be slower");
        }
        Self
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        unsafe { timeEndPeriod(1) };
    }
}

/// Media Foundation objects can be used from any thread (MTA).
struct SendPtr<T>(T);
unsafe impl<T> Send for SendPtr<T> {}

enum TransformEvent {
    NeedInput,
    HaveOutput,
}

/// Names of the installed H.264 hardware encoders, in order of preference.
pub fn hardware_encoders() -> Result<Vec<String>> {
    Ok(enumerate()?.into_iter().map(|(name, _)| name).collect())
}

fn enumerate() -> Result<Vec<(String, IMFActivate)>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    startup()?;
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        )?;
    }
    if list.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: MFTEnumEx returns an array of `count` pointers allocated with CoTaskMemAlloc.
    let items = unsafe { std::slice::from_raw_parts_mut(list, count as usize) };
    let result = items
        .iter_mut()
        .filter_map(|a| a.take())
        .map(|activate| (friendly_name(&activate), activate))
        .collect();
    unsafe { CoTaskMemFree(Some(list as *const _)) };
    Ok(result)
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut name = PWSTR::null();
    let mut len = 0;
    unsafe {
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len).is_err() {
            return "hardware encoder".into();
        }
        let s = name.to_string().unwrap_or_default();
        CoTaskMemFree(Some(name.0 as *const _));
        s
    }
}

fn set_codec_value(api: &ICodecAPI, key: &windows::core::GUID, value: VARIANT, what: &str) -> bool {
    match unsafe { api.SetValue(key, &value) } {
        Ok(()) => true,
        Err(e) => {
            debug!("parameter {what} not supported by the encoder: {e}");
            false
        }
    }
}

/// Does it contain `00 00 01 xx` with xx = SPS (NAL type 7)?
fn has_sps(data: &[u8]) -> bool {
    data.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 0x1f == 7)
}

/// Encoder parameters and the H.264 output / NV12 input types (the output first, as
/// encoders want).
fn set_types(
    transform: &IMFTransform,
    codec_api: Option<&ICodecAPI>,
    (width, height): (u32, u32),
    settings: EncoderSettings,
) -> Result<()> {
    let fps = settings.max_fps.max(1) as u64;
    let frame_size = ((width as u64) << 32) | height as u64;
    if let Some(api) = codec_api {
        set_codec_value(api, &CODECAPI_AVLowLatencyMode, VARIANT::from(true), "low latency");
        set_codec_value(
            api,
            &CODECAPI_AVEncCommonRateControlMode,
            VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            "constant bitrate",
        );
        set_codec_value(
            api,
            &CODECAPI_AVEncCommonMeanBitRate,
            VARIANT::from(settings.bitrate_bps),
            "bitrate",
        );
        set_codec_value(api, &CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "no B-frames");
        // Periodic keyframe every 10 s as a safety net; the others on request.
        set_codec_value(api, &CODECAPI_AVEncMPVGOPSize, VARIANT::from((fps * 10) as u32), "GOP");
        if settings.ltr {
            // Trust mode 1 ("trust until"): the encoder may refer to every long-term
            // reference until told to use only some (`use_ltr`).
            let control = (1u32 << 16) | LTR_SLOTS as u32;
            set_codec_value(
                api,
                &CODECAPI_AVEncVideoLTRBufferControl,
                VARIANT::from(control),
                "long-term references",
            );
        }
    }
    unsafe {
        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate_bps)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        out.SetUINT64(&MF_MT_FRAME_RATE, (fps << 32) | 1)?;
        out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
        transform.SetOutputType(0, &out, 0).context("H.264 output type")?;

        let inp = MFCreateMediaType()?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        inp.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        inp.SetUINT64(&MF_MT_FRAME_RATE, (fps << 32) | 1)?;
        inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        transform.SetInputType(0, &inp, 0).context("NV12 input type")?;
    }
    Ok(())
}

/// `activate`'s MFT, unlocked for asynchronous use with low latency.
fn activate_transform(activate: &IMFActivate) -> Result<IMFTransform> {
    let transform: IMFTransform = unsafe { activate.ActivateObject() }.context("ActivateObject")?;
    let opening = Opening::new(&transform, activate);
    unsafe {
        let attrs = transform.GetAttributes()?;
        attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).context("asynchronous MFT unlock")?;
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
    }
    opening.opened();
    Ok(transform)
}

/// Closes an MFT created from `activate` (see [`Session`]'s drop).
fn shut_down(transform: &IMFTransform, activate: &IMFActivate) {
    unsafe {
        if let Ok(shutdown) = transform.cast::<IMFShutdown>() {
            let _ = shutdown.Shutdown();
        }
        let _ = activate.ShutdownObject();
    }
}

/// An MFT whose session is being opened: closed again if that fails. Only let go,
/// it kept its hardware session, and the events thread waited for it for ever.
struct Opening(Option<(IMFTransform, IMFActivate)>);

impl Opening {
    fn new(transform: &IMFTransform, activate: &IMFActivate) -> Self {
        Self(Some((transform.clone(), activate.clone())))
    }

    /// Open: whoever has the MFT closes it.
    fn opened(mut self) {
        self.0 = None;
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some((transform, activate)) = &self.0 {
            shut_down(transform, activate);
        }
    }
}

struct Session {
    activate: IMFActivate,
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    events: Receiver<TransformEvent>,
    event_thread: Option<std::thread::JoinHandle<()>>,
    /// Size of the images given (GPU textures may be larger: they are scaled down).
    input: (u32, u32),
    width: u32,
    height: u32,
    provides_samples: bool,
    output_size: u32,
    need_input: u32,
    sequence_header: Vec<u8>,
    /// Input from GPU textures: NV12 conversion on the card + device manager for the MFT.
    gpu: Option<(Nv12Converter, IMFDXGIDeviceManager)>,
    /// The next frame must be a keyframe (stream started again by `reconfigure`).
    force_key: bool,
    /// Long-term reference marked and used by each frame given and not yet out
    /// (the outputs come in the same order: no B-frames).
    ltr_tags: VecDeque<(Option<u8>, Option<u8>)>,
    _timer: FineTimer,
}

impl Session {
    /// A session on `activate`'s MFT, `activated` already when given (the
    /// warm-up's, [`WARM`]).
    fn new(
        activate: &IMFActivate,
        activated: Option<IMFTransform>,
        input: (u32, u32),
        (width, height): (u32, u32),
        settings: EncoderSettings,
        device: Option<&ID3D11Device>,
    ) -> Result<Self> {
        let timer = FineTimer::new();
        let t0 = Instant::now();
        let warm = activated.is_some();
        let transform = match activated {
            Some(transform) => transform,
            None => activate_transform(activate)?,
        };
        let opening = Opening::new(&transform, activate);
        let t_activate = t0.elapsed();
        // With a D3D11 device the MFT reads the NV12 textures straight from the GPU.
        // The manager must be handed over before setting the input and output types.
        let manager = match device {
            Some(device) => unsafe {
                let mut token = 0u32;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let manager = manager.ok_or_else(|| anyhow!("missing DXGI manager"))?;
                manager.ResetDevice(device, token)?;
                transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                    .context("the encoder does not accept D3D11 textures")?;
                Some(manager)
            },
            None => None,
        };
        let t_manager = t0.elapsed();
        let codec_api = transform.cast::<ICodecAPI>().ok();
        set_types(&transform, codec_api.as_ref(), (width, height), settings)?;
        let t_types = t0.elapsed();
        let gpu = match (device, manager) {
            (Some(device), Some(manager)) => {
                Some((Nv12Converter::new(device, input, (width, height))?, manager))
            }
            _ => None,
        };

        let t_converter = t0.elapsed();
        let info = unsafe { transform.GetOutputStreamInfo(0) }?;
        let provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;

        let generator: IMFMediaEventGenerator = transform.cast()?;
        let (tx, events) = channel();
        let generator = SendPtr(generator);
        let event_thread = std::thread::Builder::new().name("eventi-mft".into()).spawn(move || {
            let generator = generator;
            loop {
                // Blocking: ends when the MFT is shut down (MF_E_SHUTDOWN).
                let event = match unsafe { generator.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
                    Ok(e) => e,
                    Err(e) => {
                        if e.code() != MF_E_SHUTDOWN {
                            warn!("encoder events interrupted: {e}");
                        }
                        return;
                    }
                };
                let kind = unsafe { event.GetType() }.unwrap_or(0);
                let msg = if kind == METransformNeedInput.0 as u32 {
                    TransformEvent::NeedInput
                } else if kind == METransformHaveOutput.0 as u32 {
                    TransformEvent::HaveOutput
                } else {
                    continue;
                };
                if tx.send(msg).is_err() {
                    return;
                }
            }
        })?;

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        // Said when slow or from the warm-up's MFT: a take-over still took
        // 0.7-2.2 s at the Lenovo's sign-ins (2026-12-18), the steps unknown.
        let total = t0.elapsed();
        if warm || total >= SLOW_OPEN {
            info!(
                ?t_activate,
                ?t_manager,
                ?t_types,
                ?t_converter,
                ?total,
                warm,
                "hardware encoder session opened"
            );
        } else {
            debug!(
                ?t_activate,
                ?t_manager,
                ?t_types,
                ?t_converter,
                ?total,
                "hardware encoder session opened"
            );
        }

        opening.opened();
        Ok(Self {
            activate: activate.clone(),
            transform,
            codec_api,
            events,
            event_thread: Some(event_thread),
            input,
            width,
            height,
            provides_samples,
            output_size: info.cbSize.max(1024 * 1024),
            need_input: 0,
            sequence_header: Vec::new(),
            gpu,
            force_key: false,
            ltr_tags: VecDeque::new(),
            _timer: timer,
        })
    }

    /// Applies a new bitrate or size to the open session. Opening one takes 0.8-1 s
    /// with Quick Sync (2026-11-01: ActivateObject 440-880 ms, handing over the GPU
    /// 150-250 ms, the types ~50 ms), and the image stopped meanwhile at every bitrate
    /// change: here the encoder and its link to the GPU are kept, the stream is stopped,
    /// the types set again and the converter remade if the size changed.
    fn reconfigure(
        &mut self,
        input: (u32, u32),
        (width, height): (u32, u32),
        settings: EncoderSettings,
        device: Option<&ID3D11Device>,
    ) -> Result<()> {
        let t = Instant::now();
        unsafe {
            self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).context("flush")?;
            // The HD 2500 refuses a new start of stream without the end of the old one.
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0).context("end of stream")?;
            self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0).context("end of streaming")?;
        }
        // Requests and outputs of the stream just stopped.
        while self.events.try_recv().is_ok() {}
        // Quick Sync refuses new types over the current ones (E_FAIL): another size on the
        // NUC's Iris, and on PC-LABORATORIO's HD 2500 even the same size with another
        // bitrate. The types are cleared first.
        unsafe {
            self.transform.SetInputType(0, None, 0).context("clearing the input type")?;
            self.transform.SetOutputType(0, None, 0).context("clearing the output type")?;
        }
        set_types(&self.transform, self.codec_api.as_ref(), (width, height), settings)?;
        if ((width, height) != (self.width, self.height) || input != self.input)
            && let (Some(device), Some((converter, _))) = (device, self.gpu.as_mut())
        {
            *converter = Nv12Converter::new(device, input, (width, height))?;
        }
        let info = unsafe { self.transform.GetOutputStreamInfo(0) }?;
        self.provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        self.output_size = info.cbSize.max(1024 * 1024);
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("start of streaming")?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("start of stream")?;
        }
        (self.input, self.width, self.height) = (input, width, height);
        self.need_input = 0;
        self.sequence_header.clear();
        self.force_key = true;
        self.ltr_tags.clear();
        debug!(elapsed = ?t.elapsed(), "hardware encoder reconfigured");
        Ok(())
    }

    fn handle(&mut self, event: TransformEvent, outputs: &mut VecDeque<EncodedFrame>) -> Result<()> {
        match event {
            TransformEvent::NeedInput => self.need_input += 1,
            TransformEvent::HaveOutput => {
                if let Some(frame) = self.pull_output()? {
                    outputs.push_back(frame);
                }
            }
        }
        Ok(())
    }

    fn pull_output(&mut self) -> Result<Option<EncodedFrame>> {
        let sample = if self.provides_samples {
            None
        } else {
            unsafe {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                Some(sample)
            }
        };
        let mut buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status = 0;
        let result =
            unsafe { self.transform.ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status) };
        // SAFETY: the references returned in the structure are released only once.
        let sample = unsafe { std::mem::ManuallyDrop::take(&mut buffer.pSample) };
        drop(unsafe { std::mem::ManuallyDrop::take(&mut buffer.pEvents) });

        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // The encoder proposes a new output type: it is accepted.
                unsafe {
                    let t = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &t, 0)?;
                }
                return Ok(None);
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) => return Err(e).context("ProcessOutput"),
        }
        let Some(sample) = sample else { return Ok(None) };

        let mut data = Vec::new();
        unsafe {
            let media = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            media.Lock(&mut ptr, None, Some(&mut len))?;
            data.extend_from_slice(std::slice::from_raw_parts(ptr, len as usize));
            media.Unlock()?;
        }
        let keyframe = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;

        // Some encoders put SPS/PPS only in the output type and not in the stream:
        // the decoder needs them in front of every keyframe.
        if keyframe && !has_sps(&data) {
            if self.sequence_header.is_empty() {
                self.sequence_header = self.read_sequence_header().unwrap_or_default();
            }
            if !self.sequence_header.is_empty() {
                data.splice(0..0, self.sequence_header.iter().copied());
            }
        }
        let (ltr_mark, ltr_ref) = self.ltr_tags.pop_front().unwrap_or_default();
        Ok(Some(EncodedFrame { data, keyframe, ltr_mark, ltr_ref }))
    }

    fn read_sequence_header(&self) -> Result<Vec<u8>> {
        unsafe {
            let t = self.transform.GetOutputCurrentType(0)?;
            let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)?;
            let mut blob = vec![0u8; size as usize];
            t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)?;
            Ok(blob)
        }
    }

    fn input_sample(&self, image: &BgraImage, time_100ns: i64) -> Result<IMFSample> {
        let (w, h) = (self.width as usize, self.height as usize);
        let size = w * h * 3 / 2;
        unsafe {
            let buffer = MFCreateMemoryBuffer(size as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            convert::bgra_to_nv12(image, std::slice::from_raw_parts_mut(ptr, size), w, h);
            buffer.Unlock()?;
            buffer.SetCurrentLength(size as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time_100ns)?;
            Ok(sample)
        }
    }
}

impl Session {
    fn texture_sample(&mut self, bgra: &ID3D11Texture2D, time_100ns: i64) -> Result<IMFSample> {
        let (converter, _) =
            self.gpu.as_mut().ok_or_else(|| anyhow!("encoder started without a D3D11 device"))?;
        let nv12 = converter.convert(bgra)?;
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12, 0, false)?;
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(b2.GetContiguousLength()?)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time_100ns)?;
            Ok(sample)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let t = Instant::now();
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            // Hardware MFTs created from an IMFActivate are closed with ShutdownObject;
            // without it, GetEvent in the events thread never returns.
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
        if let Some(thread) = self.event_thread.take() {
            // To be safe there is no endless wait: a stuck thread is abandoned.
            while !thread.is_finished() && t.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(5));
            }
            if thread.is_finished() {
                let _ = thread.join();
            } else {
                warn!("the encoder events thread did not end");
            }
        }
        debug!("hardware encoder closed in {:?}", t.elapsed());
    }
}

/// What the warm-up (`select::warm_up`) leaves for the first encoder of a
/// session ([`MfEncoder`]'s first frame), which kept the warm-up encoder alive
/// only and still opened a session of its own: 2.4 s at a Windows 11 sign-in
/// (Lenovo, 2026-12-18). Let go by [`release_warm`].
static WARM: Mutex<Option<Warm>> = Mutex::new(None);

struct Warm {
    /// The hardware encoder it is ([`MfEncoder::device_name`]).
    name: String,
    /// `None` once taken.
    kept: Option<Kept>,
}

enum Kept {
    /// The warm-up's session, taken over as it is, its size and settings changed
    /// as a running one's ([`Session::reconfigure`]): images from RAM (`device`
    /// `None`), or GPU textures on `device`, the one the session's capture takes
    /// too (`select::warm_up` given it: `nuvira_capture::warm_device`). Its
    /// device manager is then set already: on the Lenovo's Quick Sync at a
    /// sign-in that step alone took 0.50-1.22 s on an MFT only activated
    /// (2026-12-18), 0-10 ms on LAB.
    Session { session: Box<Session>, device: Option<ID3D11Device> },
    /// For textures from the GPU, an MFT activated and not yet given a device:
    /// Quick Sync refuses a second device manager on one MFT (E_FAIL, NUC
    /// 2026-12-18), and the session's device is the capture's, not the warm-up's.
    Activated { activate: IMFActivate, transform: IMFTransform },
}

impl Drop for Warm {
    fn drop(&mut self) {
        if let Some(Kept::Activated { activate, transform }) = &self.kept {
            shut_down(transform, activate);
        }
    }
}

// Used by one thread at a time; MF objects are MTA.
unsafe impl Send for Warm {}

/// Keeps what `encoder` started for the next encoder of this process (see
/// [`WARM`]): its session, or, with GPU input, another MFT activated.
pub(crate) fn park_warm(mut encoder: MfEncoder) -> Result<()> {
    // A session's encoder from RAM waits for this one (the capture gave
    // images in RAM, as at a sign-in screen): a session on the GPU's device
    // would not serve it, and it let that go and opened its own MFT after
    // waiting 0.3-1.1 s (LAB, Lenovo 2026-12-19). It gets an MFT activated.
    let ram_waiting =
        PARKING.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|phase| phase.ram_waiting);
    let shared = encoder.shared_device && !ram_waiting;
    if encoder.device.is_some() && encoder.shared_device && ram_waiting {
        info!("a session's encoder from RAM waits for the warm-up: an MFT activated kept for it");
    }
    // A session kept is kept idle: its picture out and the MFT's next request
    // counted, 1.4 ms after the picture on the NUC's Quick Sync. Kept before
    // that request came, a session taking it over at once (one that waited for
    // the warm-up) stopped its stream first and counted the request later as
    // one of its own stream (see `encode_sample`, MF_E_NOTACCEPTING).
    if encoder.device.is_none() || shared {
        match encoder.wait_ready(PARK_IDLE_WAIT) {
            Ok(true) => {}
            Ok(false) => info!("the warm-up's hardware encoder asked for no picture before being kept"),
            Err(e) => info!("the warm-up's hardware encoder before being kept: {e:#}"),
        }
    }
    let kept = match (&encoder.device, shared) {
        (None, _) => Kept::Session {
            session: Box::new(encoder.session.take().ok_or_else(|| anyhow!("no session"))?),
            device: None,
        },
        // On the device the session's capture takes: kept whole.
        (Some(device), true) => Kept::Session {
            session: Box::new(encoder.session.take().ok_or_else(|| anyhow!("no session"))?),
            device: Some(device.clone()),
        },
        (Some(_), false) => {
            // The warm-up's session is closed first: one MFT at a time.
            encoder.session = None;
            let (_, activate) = enumerate()?
                .into_iter()
                .find(|(name, _)| *name == encoder.name)
                .ok_or_else(|| anyhow!("{} is gone", encoder.name))?;
            let transform = activate_transform(&activate)?;
            Kept::Activated { activate, transform }
        }
    };
    *WARM.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Warm { name: encoder.name.clone(), kept: Some(kept) });
    Ok(())
}

/// The warm-up's encoder is starting, or started and on its way to
/// [`park_warm`] (with GPU input on a device of its own that closes its session
/// and activates another MFT, 0.1-0.2 s): set by a [`Parking`] while it lives.
/// A session's encoder that starts meanwhile waits for it ([`take_warm`]),
/// however young the warm-up is, instead of opening one of its own from
/// scratch next to it: two opened at once on PC-RTX had the session's
/// ActivateObject fail (0x8000FFFF) once and two NVENC sessions twice, where the
/// warm-up needed only 115-150 ms more (2026-12-18, second round); one
/// started 32 ms after the warm-up said it was ready opened its own NVENC in
/// 121 ms instead of taking the warm-up's in 30 (PC-RTX 2026-12-18); one
/// started 0.7 s before the warm-up was ready opened its own Quick Sync MFT in
/// 1.1-1.7 s next to it (Lenovo W11 sign-in screen).
static PARKING: Mutex<Option<Phase>> = Mutex::new(None);
static PARKED: std::sync::Condvar = std::sync::Condvar::new();

/// Where the warm-up's encoder is ([`PARKING`]).
#[derive(Clone, Copy, Debug)]
struct Phase {
    /// When it started.
    since: Instant,
    /// Its first picture is out: only the hand-over is left.
    handing_over: bool,
    /// A session's encoder from RAM waits for it ([`wait_parking`]): it keeps
    /// an MFT only activated ([`park_warm`]).
    ram_waiting: bool,
}

/// A session that took this long to open says how long each step took.
const SLOW_OPEN: Duration = Duration::from_millis(400);

/// The longest a session's encoder waits for the warm-up's to be parked. Past
/// it, it opens its own: a warm-up that slow (the Lenovo's at boot, 5.6 s)
/// would cost the session more. The warm-up takes 0.2-0.9 s on LAB, 0.3-0.4 s
/// on PC-RTX, 1.1-1.9 s on the Lenovo; a session there that waits for the rest
/// of it and takes it over (0.1-0.2 s at its sign-in screen) is still sooner
/// than its own encoder started next to it (1.1-1.7 s).
const PARKING_WAIT: Duration = Duration::from_millis(1200);

/// [`PARKING`] while this lives.
pub(crate) struct Parking(());

impl Parking {
    pub(crate) fn start() -> Self {
        *PARKING.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Phase { since: Instant::now(), handing_over: false, ram_waiting: false });
        Parking(())
    }

    /// The warm-up's first picture is out: only the hand-over is left.
    pub(crate) fn handing_over(&self) {
        if let Some(phase) = PARKING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            phase.handing_over = true;
        }
    }
}

impl Drop for Parking {
    fn drop(&mut self) {
        *PARKING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        PARKED.notify_all();
    }
}

/// Waits at most `limit` while the warm-up's encoder is being started or
/// parked: `true` when it waited. A warm-up only just started was not waited
/// for before (a session 30 ms into it had its first picture after 0.77-0.88 s
/// instead of 0.47-0.51 s from scratch, NUC Quick Sync): the two encoders then
/// opened at once, which failed or doubled the hardware sessions on PC-RTX and
/// slowed both on the Lenovo; the wait is bounded by `limit` anyway.
fn wait_parking(limit: Duration, from_ram: bool) -> bool {
    let mut parking = PARKING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(phase) = parking.as_mut() else { return false };
    phase.ram_waiting |= from_ram;
    let phase = *phase;
    let since_ms = phase.since.elapsed().as_millis() as u64;
    let t = Instant::now();
    let (parking, _) =
        PARKED.wait_timeout_while(parking, limit, |p| p.is_some()).unwrap_or_else(|e| e.into_inner());
    let ms = t.elapsed().as_millis() as u64;
    match parking.is_some() {
        false => info!(
            ms,
            handing_over = phase.handing_over,
            since_ms,
            "waited for the warm-up's hardware encoder to be handed over"
        ),
        true => info!(ms, "the warm-up's hardware encoder was not handed over in time"),
    }
    true
}

/// What [`park_warm`] kept is let go, if no encoder took it.
pub(crate) fn release_warm() -> bool {
    let warm = WARM.lock().unwrap_or_else(|e| e.into_inner()).take();
    warm.is_some()
}

/// What [`park_warm`] kept, for the encoder `name` with GPU input on `device`
/// or images from RAM (`None`) ([`fits`]). A whole session kept on another
/// device (the capture took a device of its own) is let go first: it would hold
/// a second hardware session next to the one this encoder opens.
fn take_warm(name: &str, device: Option<&ID3D11Device>) -> Option<Kept> {
    wait_parking(PARKING_WAIT, device.is_none());
    let mut slot = WARM.lock().unwrap_or_else(|e| e.into_inner());
    let fit = slot.as_ref().is_some_and(|w| w.name == name && fits(w.kept.as_ref(), device));
    if !fit {
        let other_gpu_session =
            slot.as_ref().is_some_and(|w| matches!(w.kept, Some(Kept::Session { device: Some(_), .. })));
        if other_gpu_session {
            let warm = slot.take();
            drop(slot);
            match device {
                Some(_) => info!(
                    "the warm-up's hardware encoder session is on another device: let go, the session opens its own"
                ),
                None => info!(
                    "the warm-up's hardware encoder session takes GPU textures, the session images from RAM: let go, the session opens its own"
                ),
            }
            drop(warm);
        }
        return None;
    }
    slot.take().and_then(|mut warm| warm.kept.take())
}

/// Whether what the warm-up kept serves a session with GPU input on `device` or
/// images from RAM (`None`). An MFT only activated has no device manager and no
/// types yet: the session gives it its own (or none, from RAM) and its own size, as
/// to one it activates itself, so it fits both. A session from RAM refused it
/// when the warm-up had GPU input and opened its own MFT, 0.5-2.3 s at a sign-in
/// where the capture gave images in RAM (Lenovo W11 2026-12-18, frozen picture
/// up to 4.9 s). A warm-up's running session serves only the same input: from
/// RAM, or textures on the very device its device manager has.
fn fits(kept: Option<&Kept>, device: Option<&ID3D11Device>) -> bool {
    match kept {
        Some(Kept::Activated { .. }) => true,
        Some(Kept::Session { device: None, .. }) => device.is_none(),
        Some(Kept::Session { device: Some(kept), .. }) => device.is_some_and(|d| d.as_raw() == kept.as_raw()),
        None => false,
    }
}

pub struct MfEncoder {
    activate: IMFActivate,
    /// Bitrate the current session was started with, and when.
    session_bitrate: u32,
    session_started: Instant,
    /// Frames per second the current session was started with.
    session_fps: u32,
    name: String,
    settings: EncoderSettings,
    /// Present if the encoder takes GPU textures instead of images in RAM.
    device: Option<ID3D11Device>,
    session: Option<Session>,
    outputs: VecDeque<EncodedFrame>,
    /// [`OUTPUT_TIMEOUT`] (shorter in the tests).
    output_timeout: Duration,
    started: Instant,
    /// Long-term reference requests for the next frame.
    next_mark: Option<u8>,
    next_use: Option<u8>,
    /// Largest picture it takes: lowered when the MFT refuses a size (VID-2).
    limit: SizeLimit,
    /// How the last refusal lowered it ([`lower_limit`]).
    last_step: Option<Step>,
    /// Sessions that failed to open in a row ([`OPEN_FAILURES`]).
    open_failures: u32,
    /// OpenH264 after the hardware encoder failed for good; GPU textures are read
    /// back into RAM for it.
    fallback: Option<OpenH264Encoder>,
    reader: TextureReader,
    readback: Vec<u8>,
    scaled: Vec<u8>,
    /// The warm-up's own encoder ([`MfEncoder::for_warm_up`]): it neither waits
    /// for itself ([`Parking`]) nor takes what a warm-up left.
    warm_up: bool,
    /// Its device is the one the session's capture takes too
    /// ([`MfEncoder::on_shared_device`]): its whole session is kept ([`park_warm`]).
    shared_device: bool,
}

// Used by one thread at a time; MF objects are MTA.
unsafe impl Send for MfEncoder {}

impl MfEncoder {
    /// First available H.264 hardware encoder.
    pub fn new(settings: EncoderSettings) -> Result<Self> {
        let (name, activate) =
            enumerate()?.into_iter().next().ok_or_else(|| anyhow!("no H.264 hardware encoder"))?;
        Ok(Self {
            activate,
            name,
            settings,
            device: None,
            session_bitrate: settings.bitrate_bps,
            session_started: Instant::now(),
            session_fps: settings.max_fps,
            session: None,
            outputs: VecDeque::new(),
            output_timeout: OUTPUT_TIMEOUT,
            started: Instant::now(),
            next_mark: None,
            next_use: None,
            // The MFT picks the level itself: kept within 5.2 at the session's rate.
            limit: SizeLimit::DEFAULT.at_fps(settings.max_fps),
            last_step: None,
            open_failures: 0,
            fallback: None,
            reader: TextureReader::default(),
            readback: Vec::new(),
            scaled: Vec::new(),
            warm_up: false,
            shared_device: false,
        })
    }

    /// This is the warm-up's encoder (`select::warm_up`).
    pub(crate) fn for_warm_up(mut self) -> Self {
        self.warm_up = true;
        self
    }

    /// The warm-up's device is the one the session's capture takes too
    /// (`select::warm_up` given it).
    pub(crate) fn on_shared_device(mut self) -> Self {
        self.shared_device = true;
        self
    }

    /// Encoder taking textures of `device` (capture on the GPU, see [`crate::gpu`]).
    pub fn with_device(settings: EncoderSettings, device: GpuDevice) -> Result<Self> {
        let mut enc = Self::new(settings)?;
        enc.device = Some(device.0);
        Ok(enc)
    }

    pub fn device_name(&self) -> &str {
        &self.name
    }

    /// Is the requested bitrate far enough from the session's to be worth a
    /// reconfiguration (a few ms, but a keyframe)? Decreases (congested network) are
    /// more urgent than increases.
    fn bitrate_restart_due(&self) -> bool {
        let ratio = self.settings.bitrate_bps as f64 / self.session_bitrate.max(1) as f64;
        let age = self.session_started.elapsed();
        (ratio < 0.85 && age > Duration::from_secs(1)) || (ratio > 1.25 && age > Duration::from_secs(3))
    }

    /// A session at `size` failed with `e`: a size refusal lowers the limit (the
    /// caller then encodes smaller, the GPU converter scales); other failures, or
    /// a refusal with no smaller step, count towards the switch to OpenH264.
    fn open_failed(&mut self, e: &anyhow::Error, size: (u32, u32)) -> Result<()> {
        if types_refused(e)
            && let Some((limit, step)) = lower_limit(self.limit, size, self.last_step)
        {
            warn!(
                "{} refuses {}x{}: at most {}x{} from now on",
                self.name, size.0, size.1, limit.long_side, limit.short_side
            );
            self.limit = limit;
            self.last_step = Some(step);
            return Ok(());
        }
        self.open_failures += 1;
        if self.open_failures >= OPEN_FAILURES {
            warn!("{} failed {} times in a row ({e:#}): OpenH264 from now on", self.name, self.open_failures);
            self.fallback = Some(OpenH264Encoder::new(self.settings)?);
        }
        Ok(())
    }

    /// OpenH264 after the hardware encoder failed: `image` scaled to `output` on the
    /// CPU when it is larger.
    fn encode_software(
        sw: &mut OpenH264Encoder,
        scaled: &mut Vec<u8>,
        image: &BgraImage,
        output: (u32, u32),
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>> {
        let (w, h) = (output.0.min(image.width) & !1, output.1.min(image.height) & !1);
        if (w, h) == (image.width, image.height) {
            return sw.encode(image, force_keyframe);
        }
        convert::scale_bgra(image, w as usize, h as usize, scaled);
        sw.encode(&BgraImage { width: w, height: h, stride: w as usize * 4, data: scaled }, force_keyframe)
    }

    /// Encodes a frame prepared by `make_sample` (image in RAM or GPU texture).
    fn encode_sample(
        &mut self,
        input: (u32, u32),
        output: (u32, u32),
        force_keyframe: bool,
        make_sample: impl FnOnce(&mut Session, i64) -> Result<IMFSample>,
    ) -> Result<Option<EncodedFrame>> {
        let (w, h) = (output.0 & !1, output.1 & !1);
        let rate_due = self.session.is_some()
            && (self.bitrate_restart_due() || self.session_fps != self.settings.max_fps);
        if let Some(session) = self.session.as_mut()
            && (rate_due || session.width != w || session.height != h || session.input != input)
        {
            info!(
                "reconfiguring the hardware encoder: {w}x{h}, bitrate from {} to {} kbit/s, {} fps",
                self.session_bitrate / 1000,
                self.settings.bitrate_bps / 1000,
                self.settings.max_fps
            );
            match session.reconfigure(input, (w, h), self.settings, self.device.as_ref()) {
                Ok(()) => {
                    self.outputs.clear();
                    self.session_bitrate = self.settings.bitrate_bps;
                    self.session_fps = self.settings.max_fps;
                    self.session_started = Instant::now();
                    // Taken: a later refusal (another picture) starts with the side.
                    self.last_step = None;
                }
                Err(e) => {
                    self.session = None;
                    // Refused size: opening it again at the same size would be refused
                    // too (a second lost); the next frame comes at the lower limit.
                    if types_refused(&e) && lower_limit(self.limit, (w, h), self.last_step).is_some() {
                        self.open_failed(&e, (w, h))?;
                        return Err(e.context("reconfiguring the hardware encoder"));
                    }
                    warn!("reconfiguring the hardware encoder failed: {e:#}; opening it again");
                }
            }
        }
        if self.session.is_none() {
            self.outputs.clear();
            // The first session of the process may take over what the warm-up left.
            let t = Instant::now();
            let warm = if self.warm_up { None } else { take_warm(&self.name, self.device.as_ref()) };
            let (kept, activated) = match warm {
                Some(Kept::Session { mut session, .. }) => {
                    match session.reconfigure(input, (w, h), self.settings, self.device.as_ref()) {
                        Ok(()) => (Some(*session), None),
                        Err(e) => {
                            info!("hardware encoder session of the warm-up not taken over: {e:#}");
                            (None, None)
                        }
                    }
                }
                Some(Kept::Activated { activate, transform }) => (None, Some((activate, transform))),
                None => (None, None),
            };
            let warm = kept.is_some() || activated.is_some();
            let opened = match (kept, activated) {
                (Some(session), _) => Ok(session),
                (None, Some((activate, transform))) => Session::new(
                    &activate,
                    Some(transform),
                    input,
                    (w, h),
                    self.settings,
                    self.device.as_ref(),
                )
                .with_context(|| format!("starting {} (activated by the warm-up)", self.name)),
                (None, None) => {
                    Session::new(&self.activate, None, input, (w, h), self.settings, self.device.as_ref())
                        .with_context(|| format!("starting {}", self.name))
                }
            };
            if warm && opened.is_ok() {
                let ms = t.elapsed().as_millis() as u64;
                info!(ms, "hardware encoder started from what the warm-up left");
            }
            let session = match opened {
                Ok(session) => session,
                Err(e) => {
                    self.open_failed(&e, (w, h))?;
                    return Err(e);
                }
            };
            self.open_failures = 0;
            self.last_step = None;
            self.session_bitrate = self.settings.bitrate_bps;
            self.session_fps = self.settings.max_fps;
            self.session_started = Instant::now();
            let source = if self.device.is_some() { "GPU texture" } else { "RAM" };
            info!("hardware encoder {} started at {w}x{h}, input from {source}", self.name);
            self.session = Some(session);
        }
        let session = self.session.as_mut().expect("session started");

        // Waits until the encoder is ready to take a frame.
        let t_wait = Instant::now();
        while let Ok(event) = session.events.try_recv() {
            session.handle(event, &mut self.outputs)?;
        }
        while session.need_input == 0 && self.outputs.is_empty() {
            match session.events.recv_timeout(INPUT_TIMEOUT) {
                Ok(event) => session.handle(event, &mut self.outputs)?,
                Err(RecvTimeoutError::Timeout) => bail!("the encoder does not accept frames"),
                Err(RecvTimeoutError::Disconnected) => bail!("encoder closed"),
            }
        }

        // The output of an earlier picture came after its time ([`OUTPUT_TIMEOUT`]):
        // it is given back now and this picture is not encoded. Given back as this
        // one's, every later picture was shown one behind, until the session's end. A
        // keyframe asked for stays asked: the caller sees that this is not one.
        if let Some(late) = self.outputs.pop_front() {
            debug!(keyframe = late.keyframe, "late output of the hardware encoder given back");
            return Ok(Some(late));
        }

        let force_keyframe = force_keyframe || std::mem::take(&mut session.force_key);
        if force_keyframe && let Some(api) = &session.codec_api {
            set_codec_value(api, &CODECAPI_AVEncVideoForceKeyFrame, VARIANT::from(1u32), "keyframe");
        }
        // A keyframe needs no reference, and the encoder marks it on its own.
        let (mark, use_) = (self.next_mark.take(), self.next_use.take());
        let mut tag = (None, None);
        if let Some(api) = session.codec_api.as_ref().filter(|_| self.settings.ltr && !force_keyframe) {
            if let Some(slot) = use_ {
                let value = (1u32 << 16) | (1u32 << slot);
                tag.1 =
                    set_codec_value(api, &CODECAPI_AVEncVideoUseLTRFrame, VARIANT::from(value), "use LTR")
                        .then_some(slot);
            }
            if let Some(slot) = mark {
                tag.0 = set_codec_value(
                    api,
                    &CODECAPI_AVEncVideoMarkLTRFrame,
                    VARIANT::from(slot as u32),
                    "mark LTR",
                )
                .then_some(slot);
            }
        }
        let waited_input = t_wait.elapsed();
        let time = (self.started.elapsed().as_nanos() / 100) as i64;
        let t_convert = Instant::now();
        let sample = make_sample(session, time)?;
        let converted = t_convert.elapsed();
        let t_encode = Instant::now();
        // A request counted that the MFT does not have (MF_E_NOTACCEPTING): one
        // of the stream stopped by `reconfigure` that reached the events
        // thread after it had emptied the channel. Quick Sync queues one ~10 ms
        // after its stream is stopped, so a session that took over a warm-up
        // still busy with its picture counted it (LAB, Lenovo 2026-12-19; NUC
        // test: 1 in 1 such take-overs): the next picture was refused, and as a
        // refusal returned before the MFT's outputs were read it went on asking
        // for none, every picture refused for 4-11 s. The count is cleared and
        // the picture given again at the MFT's next request, its outputs read
        // meanwhile.
        let mut refused = 0;
        loop {
            match unsafe { session.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => break,
                Err(e) if e.code() == MF_E_NOTACCEPTING && refused < NOT_ACCEPTING_RETRIES => {
                    refused += 1;
                    session.need_input = 0;
                    let deadline = Instant::now() + INPUT_TIMEOUT;
                    while session.need_input == 0 {
                        match session.events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        {
                            Ok(event) => session.handle(event, &mut self.outputs)?,
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => bail!("encoder closed"),
                        }
                    }
                }
                Err(e) => {
                    if e.code() == MF_E_NOTACCEPTING {
                        // Still refused: a session of its own from the next picture.
                        self.session = None;
                    }
                    return Err(e).context("ProcessInput");
                }
            }
        }
        if refused > 0 {
            info!(
                refused,
                "the hardware encoder refused a picture it had asked for: given again at its next request"
            );
        }
        session.need_input -= 1;
        session.ltr_tags.push_back(tag);

        // Waits for this frame's output, with a limit: if it does not arrive in time
        // it will be returned at the next call.
        let deadline = Instant::now() + self.output_timeout;
        while self.outputs.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            match session.events.recv_timeout(left) {
                Ok(event) => session.handle(event, &mut self.outputs)?,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => bail!("encoder closed"),
            }
        }
        tracing::trace!(
            ?waited_input,
            ?converted,
            encoded = ?t_encode.elapsed(),
            ready = self.outputs.len(),
            "hardware frame"
        );
        Ok(self.outputs.pop_front())
    }
}

impl VideoEncoder for MfEncoder {
    fn name(&self) -> &'static str {
        if self.fallback.is_some() { "openh264 (Media Foundation failed)" } else { "mediafoundation" }
    }

    fn max_size(&self) -> SizeLimit {
        self.fallback.as_ref().map_or(self.limit, |sw| sw.max_size())
    }

    fn encode(&mut self, image: &BgraImage, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        if let Some(sw) = &mut self.fallback {
            return sw.encode(image, force_keyframe);
        }
        if self.device.is_some() {
            bail!("encoder configured for GPU textures");
        }
        let size = (image.width, image.height);
        self.encode_sample(size, size, force_keyframe, |session, time| session.input_sample(image, time))
    }

    fn encode_texture(
        &mut self,
        texture: &GpuTexture,
        input: (u32, u32),
        output: (u32, u32),
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>> {
        if let Some(sw) = &mut self.fallback {
            let device =
                self.device.as_ref().ok_or_else(|| anyhow!("encoder started without a D3D11 device"))?;
            let (w, h) = self.reader.read(device, &texture.0, &mut self.readback)?;
            let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &self.readback };
            return Self::encode_software(sw, &mut self.scaled, &image, output, force_keyframe);
        }
        self.encode_sample(input, output, force_keyframe, |session, time| {
            session.texture_sample(&texture.0, time)
        })
    }

    fn accepts_textures(&self) -> bool {
        self.device.is_some()
    }

    fn set_bitrate(&mut self, bps: u32) {
        // Quick Sync through Media Foundation ignores CODECAPI_AVEncCommonMeanBitRate
        // changes while streaming (measured: 1 Mbit/s asked, 6 produced): the new value is
        // applied by stopping the stream and setting the types again (`reconfigure`), with
        // hysteresis. Measured after that: 1.6 Mbit/s asked, 1.5-1.6 sent.
        self.settings.bitrate_bps = bps;
        if let Some(sw) = &mut self.fallback {
            sw.set_bitrate(bps);
        }
    }

    fn set_max_fps(&mut self, fps: u32) {
        // Applied like the bitrate, but at once: it changes only when a person
        // chooses another quality. The limit of the size never goes up again.
        self.settings.max_fps = fps.max(1);
        self.limit = self.limit.at_fps(fps);
        if let Some(sw) = &mut self.fallback {
            sw.set_max_fps(fps);
        }
    }

    fn mark_ltr(&mut self, slot: u8) -> bool {
        if self.fallback.is_some() || !self.settings.ltr || slot >= LTR_SLOTS {
            return false;
        }
        self.next_mark = Some(slot);
        true
    }

    fn use_ltr(&mut self, slot: u8) -> bool {
        if self.fallback.is_some() || !self.settings.ltr || slot >= LTR_SLOTS {
            return false;
        }
        self.next_use = Some(slot);
        true
    }

    fn wait_ready(&mut self, timeout: Duration) -> Result<bool> {
        // Before the first frame the session does not exist yet: it is created in `encode`.
        let Some(session) = self.session.as_mut() else { return Ok(true) };
        let deadline = Instant::now() + timeout;
        while session.need_input == 0 {
            match session.events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) => session.handle(event, &mut self.outputs)?,
                Err(RecvTimeoutError::Timeout) => return Ok(false),
                Err(RecvTimeoutError::Disconnected) => bail!("encoder closed"),
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test that needs a hardware MFT ends here on a computer without it; with
    /// `NUVIRA_EXPECT_MF=1` (a computer that has it) that is a failure.
    fn skip(why: &str) {
        let expected = std::env::var("NUVIRA_EXPECT_MF").is_ok_and(|v| v == "1");
        assert!(!expected, "NUVIRA_EXPECT_MF=1 but {why}");
        eprintln!("{why}: skipped");
    }

    /// The pictures refused, and the one taken ([`step_down`]).
    type Steps = (Vec<(u32, u32)>, Option<(u32, u32)>);

    /// Steps down from a limit of 8192 on a side, refusing each time the picture
    /// the pipeline makes of a `screen` under the limit, until `takes` accepts one:
    /// the pictures refused and the one taken.
    fn step_down(screen: (u32, u32), takes: impl Fn(u32, u32) -> bool) -> Steps {
        let (mut limit, mut last) = (SizeLimit::sides(8192, 8192), None);
        let mut refused = Vec::new();
        loop {
            let size = crate::encoded_size(screen.0, screen.1, (0, 0), limit);
            if takes(size.0, size.1) {
                return (refused, Some(size));
            }
            refused.push(size);
            let Some((next, step)) = lower_limit(limit, size, last) else { return (refused, None) };
            assert!(next.long_side <= limit.long_side && next.area <= limit.area, "never up again");
            (limit, last) = (next, Some(step));
        }
    }

    #[test]
    fn size_refusals_step_down() {
        // HD 2500: 2560x1440 refused -> at most 1920 on a side, which a 1440p screen
        // gets as 1920x1080.
        let (qhd, step) = lower_limit(SizeLimit::DEFAULT, (2560, 1440), None).expect("a step below 1440p");
        assert_eq!(step, Step::Side);
        assert_eq!((qhd.long_side, qhd.short_side, qhd.area), (1920, 1920, SizeLimit::DEFAULT.area));
        assert_eq!(crate::encoded_size(2560, 1440, (0, 0), qhd), (1920, 1080));
        // That picture refused in turn: by area now, below 1920x1080's (1600x900's),
        // the sides kept.
        let (hd, step) = lower_limit(qhd, (1920, 1080), Some(Step::Side)).expect("by area");
        assert_eq!(step, Step::Area);
        assert_eq!((hd.long_side, hd.area), (1920, 1600 * 900));
        assert_eq!(crate::encoded_size(1920, 1080, (0, 0), hd), (1600, 900));
        // And then the side again.
        let (next, step) = lower_limit(hd, (1600, 900), Some(Step::Area)).unwrap();
        assert_eq!((next.long_side, step), (1280, Step::Side));
        // 4K refused: 2560 on a side (2560x1440), as by area before.
        let (uhd, _) = lower_limit(SizeLimit::DEFAULT, (3840, 2160), None).unwrap();
        assert_eq!(crate::encoded_size(3840, 2160, (0, 0), uhd), (2560, 1440));
        // Nothing below 1280x720: then the failures count.
        assert_eq!(lower_limit(SizeLimit::sides(1280, 720), (1280, 720), None), None);
        assert_eq!(lower_limit(SizeLimit::sides(1280, 720), (1280, 720), Some(Step::Side)), None);
    }

    /// Wide pictures shrink only as much as the refused side asks: Quick Sync
    /// refuses more than 4096 on a side (NUC, 2026-12-15) and takes 4096x1152 for
    /// 5120x1440, where steps by area alone gave 2560x720 (and 2560x450 for 6144x1080).
    #[test]
    fn wide_refusals_keep_the_picture_as_large_as_taken() {
        let quick_sync = |w: u32, h: u32| w.max(h) <= 4096;
        assert_eq!(step_down((5120, 1440), quick_sync), (vec![(5120, 1440)], Some((4096, 1152))));
        assert_eq!(step_down((6144, 1080), quick_sync), (vec![(6144, 1080)], Some((4096, 720))));
        // An encoder taking 3840 at most: 4096x1152 refused too, then by area (that
        // of 2560x1600), the aspect kept.
        let at_most_3840 = |w: u32, h: u32| w.max(h) <= 3840;
        assert_eq!(
            step_down((5120, 1440), at_most_3840),
            (vec![(5120, 1440), (4096, 1152)], Some((3796, 1068)))
        );
        // An encoder refusing by area (1920x1200 at most): the side first, then the
        // area.
        let by_area = |w: u32, h: u32| u64::from(w) * u64::from(h) <= 1920 * 1200;
        let (refused, taken) = step_down((3840, 2160), by_area);
        assert_eq!(refused, vec![(3840, 2160), (2560, 1440)]);
        assert_eq!(taken, Some((2014, 1132)));
        // One refusing more than 1920 on a side (the HD 2500?): one step more.
        let at_most_1920 = |w: u32, h: u32| w.max(h) <= 1920;
        let (refused, taken) = step_down((3840, 2160), at_most_1920);
        assert_eq!((refused.len(), taken), (3, Some((1920, 1080))));
        assert_eq!(step_down((2560, 1440), at_most_1920), (vec![(2560, 1440)], Some((1920, 1080))));
    }

    /// Refusals always end: every step makes the picture smaller, and below
    /// 1280x720 there is none, whatever the screen (the failures then count).
    #[test]
    fn refusals_end() {
        for screen in [(8192, 8192), (7680, 2160), (5120, 1440), (3840, 3240), (2160, 3840), (1920, 1080)] {
            let (refused, taken) = step_down(screen, |_, _| false);
            assert_eq!(taken, None);
            assert!(
                refused
                    .windows(2)
                    .all(|w| u64::from(w[1].0) * u64::from(w[1].1) < u64::from(w[0].0) * u64::from(w[0].1)),
                "{screen:?}: {refused:?}"
            );
            assert!(refused.len() <= SIDE_STEPS.len() + SIZE_STEPS.len() + 1, "{screen:?}: {refused:?}");
            let last = refused.last().unwrap();
            let area = u64::from(last.0) * u64::from(last.1);
            assert!(last.0.max(last.1) <= 1280 || area <= 1280 * 720, "{screen:?}: {refused:?}");
        }
    }

    #[test]
    fn invalid_media_type_is_a_refusal() {
        let refused = anyhow::Error::from(windows::core::Error::from(MF_E_INVALIDMEDIATYPE))
            .context("H.264 output type")
            .context("starting Intel QSV");
        assert!(types_refused(&refused));
        let other = anyhow::Error::from(windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
            .context("ActivateObject");
        assert!(!types_refused(&other));
        assert!(!types_refused(&anyhow!("the encoder does not accept frames")));
    }

    /// After [`OPEN_FAILURES`] failed sessions the encoder goes over to OpenH264,
    /// reports its limit and still takes the capture's GPU textures (read back),
    /// scaled to the size asked. Needs a hardware MFT and a D3D11 device.
    #[test]
    fn falls_back_to_openh264_after_repeated_failures() {
        let Ok(device) = crate::gpu::create_device() else {
            skip("no D3D11 device");
            return;
        };
        let mut enc = match MfEncoder::with_device(EncoderSettings::default(), GpuDevice(device.clone())) {
            Ok(enc) => enc,
            Err(e) => {
                skip(&format!("no hardware encoder ({e:#})"));
                return;
            }
        };
        for i in 1..OPEN_FAILURES {
            enc.open_failed(&anyhow!("broken"), (1920, 1080)).unwrap();
            assert!(enc.fallback.is_none(), "after {i} failures");
            assert_eq!(enc.max_size(), SizeLimit::DEFAULT.at_fps(60));
        }
        // A size refusal with a step left does not count.
        let refused = anyhow::Error::from(windows::core::Error::from(MF_E_INVALIDMEDIATYPE));
        enc.open_failed(&refused, (2560, 1440)).unwrap();
        assert!(enc.fallback.is_none());
        assert_eq!(enc.max_size().long_side, 1920);
        enc.open_failed(&anyhow!("broken"), (1920, 1080)).unwrap();
        assert!(enc.fallback.is_some());
        assert_eq!(enc.max_size(), SizeLimit::OPENH264);
        assert!(enc.name().starts_with("openh264"));
        assert!(enc.accepts_textures(), "the capture keeps its GPU textures");

        let (w, h) = (640u32, 360u32);
        let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 253) as u8).collect();
        let texture = GpuTexture(crate::gpu::upload_bgra(&device, w, h, &data).unwrap());
        let frame = enc.encode_texture(&texture, (w, h), (320, 180), true).unwrap().expect("frame");
        assert!(frame.keyframe);
        let mut decoder = crate::OpenH264Decoder::new().unwrap();
        let yuv = crate::VideoDecoder::decode(&mut decoder, &frame.data).unwrap().expect("picture");
        assert_eq!((yuv.width, yuv.height), (320, 180));
        let frame = enc.encode_texture(&texture, (w, h), (w, h), true).unwrap().expect("frame");
        let yuv = crate::VideoDecoder::decode(&mut decoder, &frame.data).unwrap().expect("picture");
        assert_eq!((yuv.width, yuv.height), (w, h));
    }

    /// GPU textures larger than the MFT takes (PC-LABORATORIO's HD 2500 refuses
    /// 2560x1440 and 3840x2160): the first frame is refused and lowers the limit,
    /// the next ones, asked at the size the pipeline then computes, are encoded on
    /// the GPU. An MFT that takes the size just encodes it. Needs a hardware MFT.
    #[test]
    fn texture_beyond_the_limit_gets_a_smaller_size() {
        let Ok(device) = crate::gpu::create_device() else {
            skip("no D3D11 device");
            return;
        };
        for (w, h) in [(2560u32, 1440u32), (3840, 2160)] {
            let opened = MfEncoder::with_device(EncoderSettings::default(), GpuDevice(device.clone()));
            let mut enc = match opened {
                Ok(enc) => enc,
                Err(e) => {
                    skip(&format!("no hardware encoder ({e:#})"));
                    return;
                }
            };
            let data = vec![0x80u8; (w * h * 4) as usize];
            let texture = GpuTexture(crate::gpu::upload_bgra(&device, w, h, &data).unwrap());
            let mut decoder = crate::OpenH264Decoder::new().unwrap();
            let mut decoded = None;
            let mut refusals = 0;
            for _ in 0..60 {
                let size = crate::encoded_size(w, h, (0, 0), enc.max_size());
                match enc.encode_texture(&texture, (w, h), size, true) {
                    Ok(Some(frame)) => {
                        if let Some(yuv) = crate::VideoDecoder::decode(&mut decoder, &frame.data).unwrap() {
                            decoded = Some((yuv.width, yuv.height));
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        refusals += 1;
                        eprintln!("{w}x{h} at {}x{}: {e:#}", size.0, size.1);
                        assert!(refusals <= SIDE_STEPS.len() + SIZE_STEPS.len(), "still refused: {e:#}");
                    }
                }
            }
            let decoded = decoded.expect("no picture");
            eprintln!(
                "{w}x{h} -> encoded {}x{} by {} after {refusals} refusals",
                decoded.0,
                decoded.1,
                enc.name()
            );
            assert!(enc.fallback.is_none(), "went over to OpenH264");
            assert!(enc.max_size().fits(decoded.0, decoded.1));
            if refusals == 0 {
                assert_eq!(decoded, (w, h));
            }
        }
    }

    /// Sizes at the hardware encoders' limit, as the pipeline computes them: Media
    /// Foundation writes level 5.2 at most and OpenH264 decodes them. A 4K screen
    /// above a 1080p one was 3344x2822 before (36,993 macroblocks), which OpenH264
    /// refused at every frame. Needs a hardware MFT.
    #[test]
    fn largest_pictures_decode_with_openh264() {
        for (sw, sh) in
            [(3840u32, 3240u32), (3360, 2808), (5120, 2880), (2880, 5120), (3840, 2400), (4096, 2304)]
        {
            let settings = EncoderSettings { max_fps: 60, ..EncoderSettings::default() };
            let (w, h) = crate::encoded_size(sw, sh, (0, 0), SizeLimit::DEFAULT.at_fps(settings.max_fps));
            let mut enc = match MfEncoder::new(settings) {
                Ok(enc) => enc,
                Err(e) => {
                    skip(&format!("no hardware encoder ({e:#})"));
                    return;
                }
            };
            let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
            let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
            let mut decoder = crate::OpenH264Decoder::new().unwrap();
            let mut checked = false;
            for i in 0..8 {
                if let Some(frame) = enc.encode(&image, i == 0).unwrap() {
                    let d = &frame.data;
                    let at = d.windows(4).position(|s| s[..3] == [0, 0, 1] && s[3] & 0x1f == 7).expect("SPS");
                    let decoded = crate::VideoDecoder::decode(&mut decoder, d).map(|_| ());
                    eprintln!("{sw}x{sh} -> {w}x{h} by {}: level_idc {}", enc.name(), d[at + 6]);
                    assert!(d[at + 6] <= 52, "level {}", d[at + 6]);
                    assert!(decoded.is_ok(), "{w}x{h}: {decoded:?}");
                    checked = true;
                    break;
                }
            }
            assert!(checked, "no frame");
        }
    }

    /// HRESULT of the first Windows error in `e`'s chain.
    fn hresult(e: &anyhow::Error) -> Option<windows::core::HRESULT> {
        e.chain().filter_map(|c| c.downcast_ref::<windows::core::Error>()).map(|e| e.code()).next()
    }

    /// Encodes `frames` frames of a `w` x `h` GPU texture the way the capture
    /// pipeline does (output size from [`crate::encoded_size`] and the encoder's
    /// current limit, input = the texture) and decodes them with OpenH264. Returns
    /// the refusals met, the decoded frames and their size.
    fn encode_like_the_pipeline(
        enc: &mut MfEncoder,
        device: &ID3D11Device,
        (w, h): (u32, u32),
        frames: u32,
    ) -> (Vec<windows::core::HRESULT>, u32, Option<(u32, u32)>) {
        let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 249) as u8).collect();
        let texture = GpuTexture(crate::gpu::upload_bgra(device, w, h, &data).unwrap());
        let mut decoder = crate::OpenH264Decoder::new().unwrap();
        let (mut refusals, mut decoded, mut size_seen) = (Vec::new(), 0, None);
        for _ in 0..frames + (SIDE_STEPS.len() + SIZE_STEPS.len()) as u32 + 8 {
            let size = crate::encoded_size(w, h, (0, 0), enc.max_size());
            match enc.encode_texture(&texture, (w, h), size, decoded == 0) {
                Ok(Some(frame)) => {
                    let yuv = crate::VideoDecoder::decode(&mut decoder, &frame.data)
                        .unwrap_or_else(|e| panic!("OpenH264 refused {}x{}: {e:#}", size.0, size.1));
                    if let Some(yuv) = yuv {
                        decoded += 1;
                        size_seen = Some((yuv.width, yuv.height));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    let code = hresult(&e);
                    eprintln!(
                        "{w}x{h} asked at {}x{}: refused with {:#010X} ({e:#}); limit now {}x{}",
                        size.0,
                        size.1,
                        code.map_or(0, |c| c.0 as u32),
                        enc.max_size().long_side,
                        enc.max_size().short_side
                    );
                    assert!(types_refused(&e), "not a size refusal: {e:#}");
                    refusals.push(code.expect("a Windows error"));
                    assert!(refusals.len() <= SIDE_STEPS.len() + SIZE_STEPS.len(), "still refused: {e:#}");
                }
            }
            if decoded >= frames {
                break;
            }
        }
        (refusals, decoded, size_seen)
    }

    /// The first session's encoder takes over the warm-up's hardware session
    /// (`select::warm_up`) on its own device and at its own size, and its
    /// pictures decode at that size; then, for comparison, a session opened anew
    /// on the same device. Prints the times. Needs a hardware MFT: `--ignored`.
    #[test]
    #[ignore]
    fn the_first_session_takes_over_the_warm_up() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        let settings = EncoderSettings { max_fps: 30, ..EncoderSettings::default() };
        let (w, h) = (1366, 768);
        // Textures from the GPU (the capture's own device), then images from RAM.
        for plan in [crate::EncoderPlan::HardwareGpu, crate::EncoderPlan::Hardware] {
            let t = Instant::now();
            let mut warm = crate::select::warm_up(plan, settings, None).expect("warm-up");
            eprintln!("{plan:?}: warm-up {:?}", t.elapsed());
            let t = Instant::now();
            warm.hand_over();
            eprintln!("{plan:?}: kept for the first session in {:?}", t.elapsed());
            assert!(WARM.lock().unwrap().is_some(), "kept apart");
            let device = crate::gpu::create_device().expect("D3D11 device");
            let first = |kept: bool| {
                let t = Instant::now();
                let (decoded, size) = match plan {
                    crate::EncoderPlan::HardwareGpu => {
                        let mut enc = MfEncoder::with_device(settings, GpuDevice(device.clone())).unwrap();
                        let (refusals, decoded, size) =
                            encode_like_the_pipeline(&mut enc, &device, (w, h), 1);
                        assert!(refusals.is_empty() && enc.fallback.is_none());
                        (decoded, size)
                    }
                    _ => {
                        let mut enc = MfEncoder::new(settings).unwrap();
                        let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 249) as u8).collect();
                        let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
                        let mut decoder = crate::OpenH264Decoder::new().unwrap();
                        let mut found = (0, None);
                        for i in 0..20 {
                            if let Some(frame) = enc.encode(&image, i == 0).unwrap()
                                && let Some(yuv) =
                                    crate::VideoDecoder::decode(&mut decoder, &frame.data).unwrap()
                            {
                                found = (1, Some((yuv.width, yuv.height)));
                                break;
                            }
                        }
                        found
                    }
                };
                eprintln!("{plan:?}: first picture {:?} (warm session {})", t.elapsed(), kept);
                assert_eq!((decoded, size), (1, Some((w, h))));
            };
            first(true);
            assert!(WARM.lock().unwrap().is_none(), "taken over");
            first(false);
            drop(warm);
        }
    }

    /// The warm-up on the device the session's capture takes too (as the agent
    /// does, `nuvira_capture::warm_device`): its whole session is kept, its
    /// device manager set, and a session's encoder on that device takes it over
    /// and decodes at its own size; on another device it is let go (no second
    /// hardware session kept next to the session's own). Needs a hardware MFT:
    /// `--ignored`.
    #[test]
    #[ignore]
    fn a_session_on_the_warm_up_device_takes_its_whole_session() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        let settings = EncoderSettings { max_fps: 30, ..EncoderSettings::default() };
        let device = crate::gpu::create_device().expect("D3D11 device");
        let warm_up = || {
            let t = Instant::now();
            let mut warm = crate::select::warm_up(
                crate::EncoderPlan::HardwareGpu,
                settings,
                Some(GpuDevice(device.clone())),
            )
            .expect("warm-up");
            warm.hand_over();
            eprintln!("warm-up on the shared device, kept in {:?}", t.elapsed());
            assert!(
                matches!(
                    WARM.lock().unwrap().as_ref().and_then(|w| w.kept.as_ref()),
                    Some(Kept::Session { device: Some(_), .. })
                ),
                "the whole session kept"
            );
            warm
        };
        for (w, h) in [(1920, 1080), (1366, 768)] {
            let warm = warm_up();
            let t = Instant::now();
            let mut enc = MfEncoder::with_device(settings, GpuDevice(device.clone())).unwrap();
            let (refusals, decoded, size) = encode_like_the_pipeline(&mut enc, &device, (w, h), 1);
            eprintln!("{w}x{h}: first picture {:?} on the warm-up's session", t.elapsed());
            assert!(refusals.is_empty() && enc.fallback.is_none(), "{refusals:?}");
            assert_eq!((decoded, size), (1, Some((w, h))));
            assert!(WARM.lock().unwrap().is_none(), "taken over");
            // The same encoder goes on at another size.
            let other = (w - 128, h - 64);
            let (refusals, decoded, size) = encode_like_the_pipeline(&mut enc, &device, other, 1);
            assert!(refusals.is_empty() && decoded == 1 && size == Some(other));
            drop(enc);
            drop(warm);
        }
        // A session on another device (the capture made its own): let go.
        let warm = warm_up();
        let other = crate::gpu::create_device().expect("D3D11 device");
        let t = Instant::now();
        let mut enc = MfEncoder::with_device(settings, GpuDevice(other.clone())).unwrap();
        let (refusals, decoded, size) = encode_like_the_pipeline(&mut enc, &other, (1366, 768), 1);
        eprintln!("another device: first picture {:?} on its own session", t.elapsed());
        assert!(refusals.is_empty() && decoded == 1 && size == Some((1366, 768)));
        assert!(WARM.lock().unwrap().is_none(), "let go");
        drop(enc);
        drop(warm);
    }

    /// The device the session's capture takes is made within the warm-up: a
    /// session's encoder starting meanwhile already waits for it (PC-RTX
    /// 2026-12-19: one started while the device was being made let the
    /// warm-up's session go). Only for GPU input; with no device made the
    /// warm-up makes its own and leaves an MFT only activated, as before.
    /// Needs a hardware MFT: `--ignored`.
    #[test]
    #[ignore]
    fn the_warm_up_device_is_made_while_sessions_wait_for_it() {
        let settings = EncoderSettings { max_fps: 30, ..EncoderSettings::default() };
        let device = crate::gpu::create_device().expect("D3D11 device");
        let made = std::cell::Cell::new(false);
        let mut warm = crate::select::warm_up_with(crate::EncoderPlan::HardwareGpu, settings, || {
            assert!(PARKING.lock().unwrap().is_some(), "a session's encoder waits meanwhile");
            made.set(true);
            Some(GpuDevice(device.clone()))
        })
        .expect("warm-up");
        assert!(made.get());
        warm.hand_over();
        assert!(matches!(
            WARM.lock().unwrap().as_ref().and_then(|w| w.kept.as_ref()),
            Some(Kept::Session { device: Some(_), .. })
        ));
        assert!(release_warm());
        drop(warm);
        // No device made: an MFT only activated.
        let mut warm =
            crate::select::warm_up_with(crate::EncoderPlan::HardwareGpu, settings, || None).expect("warm-up");
        warm.hand_over();
        assert!(matches!(
            WARM.lock().unwrap().as_ref().and_then(|w| w.kept.as_ref()),
            Some(Kept::Activated { .. })
        ));
        assert!(release_warm());
        drop(warm);
        // Images from RAM: no device asked for.
        let mut warm = crate::select::warm_up_with(crate::EncoderPlan::Hardware, settings, || {
            panic!("no device for images from RAM")
        })
        .expect("warm-up");
        warm.hand_over();
        assert!(matches!(
            WARM.lock().unwrap().as_ref().and_then(|w| w.kept.as_ref()),
            Some(Kept::Session { device: None, .. })
        ));
        assert!(release_warm());
        drop(warm);
    }

    /// A session's encoder starting while the warm-up's is starting or being
    /// handed over waits for it (bounded), also one only just started, and not
    /// at all otherwise.
    #[test]
    fn a_session_waits_for_the_warm_up_being_handed_over() {
        assert!(!wait_parking(PARKING_WAIT, false), "nothing to wait for");
        // Only just started: waited for too (PC-RTX: two NVENC opened at once).
        let parking = Parking::start();
        let t = Instant::now();
        let starting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(parking);
        });
        assert!(wait_parking(PARKING_WAIT, false), "only just started");
        assert!(t.elapsed() >= Duration::from_millis(50), "{:?}", t.elapsed());
        starting.join().unwrap();
        let parking = Parking::start();
        parking.handing_over();
        let t = Instant::now();
        let handing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(parking);
        });
        assert!(wait_parking(PARKING_WAIT, false));
        let waited = t.elapsed();
        assert!(waited >= Duration::from_millis(50) && waited < PARKING_WAIT, "{waited:?}");
        handing.join().unwrap();
        // Never handed over: the wait ends at the limit.
        let parking = Parking::start();
        parking.handing_over();
        let t = Instant::now();
        assert!(wait_parking(Duration::from_millis(80), false));
        assert!(t.elapsed() >= Duration::from_millis(70));
        drop(parking);
        assert!(!wait_parking(PARKING_WAIT, false));
    }

    /// The race seen on PC-RTX (2026-12-18): a session's encoder that starts
    /// after the warm-up said it was ready but before its encoder was handed
    /// over takes it over instead of opening its own. Images from RAM and
    /// textures from the GPU. Needs a hardware MFT: `--ignored`.
    #[test]
    #[ignore]
    fn a_session_in_the_hand_over_gap_takes_the_warm_up() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        let settings = EncoderSettings { max_fps: 30, ..EncoderSettings::default() };
        let (w, h) = (1366, 768);
        for plan in [crate::EncoderPlan::Hardware, crate::EncoderPlan::HardwareGpu] {
            let mut warm = crate::select::warm_up(plan, settings, None).expect("warm-up");
            let device = crate::gpu::create_device().expect("D3D11 device");
            let session = std::thread::spawn(move || {
                let t = Instant::now();
                match plan {
                    crate::EncoderPlan::HardwareGpu => {
                        let mut enc = MfEncoder::with_device(settings, GpuDevice(device.clone())).unwrap();
                        let (refusals, decoded, _) = encode_like_the_pipeline(&mut enc, &device, (w, h), 1);
                        assert!(refusals.is_empty() && decoded == 1);
                    }
                    _ => {
                        let mut enc = MfEncoder::new(settings).unwrap();
                        let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 249) as u8).collect();
                        let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
                        for i in 0..20 {
                            if enc.encode(&image, i == 0).unwrap().is_some() {
                                break;
                            }
                        }
                    }
                }
                t.elapsed()
            });
            // The gap: "ready" said, the encoder not handed over yet.
            std::thread::sleep(Duration::from_millis(20));
            let t = Instant::now();
            warm.hand_over();
            eprintln!("{plan:?}: handed over in {:?}", t.elapsed());
            let took = session.join().unwrap();
            eprintln!("{plan:?}: the session's first picture after {took:?}");
            assert!(WARM.lock().unwrap().is_none(), "{plan:?}: taken over by the session");
            drop(warm);
        }
    }

    /// Encodes `frames` RAM images of `w`x`h` with `enc` until OpenH264 decodes
    /// one: its size.
    fn first_ram_picture(enc: &mut MfEncoder, (w, h): (u32, u32)) -> Option<(u32, u32)> {
        let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 249) as u8).collect();
        let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
        let mut decoder = crate::OpenH264Decoder::new().unwrap();
        for i in 0..20 {
            if let Some(frame) = enc.encode(&image, i == 0).unwrap()
                && let Some(yuv) = crate::VideoDecoder::decode(&mut decoder, &frame.data).unwrap()
            {
                return Some((yuv.width, yuv.height));
            }
        }
        None
    }

    /// The Lenovo's case (2026-12-18): the warm-up had GPU input and left an
    /// MFT only activated, the session's capture gave images in RAM. The session
    /// takes that MFT (no device manager: types for RAM input at its own size,
    /// not the warm-up's 1080p) and its pictures decode at its size; then, for
    /// comparison, a session from RAM opened anew. Needs a hardware MFT:
    /// `--ignored`.
    #[test]
    #[ignore]
    fn a_session_from_ram_takes_the_gpu_warm_up() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        let settings = EncoderSettings { max_fps: 30, ..EncoderSettings::default() };
        for (w, h) in [(1366, 768), (1920, 1080), (1280, 1024)] {
            let mut warm =
                crate::select::warm_up(crate::EncoderPlan::HardwareGpu, settings, None).expect("warm-up");
            warm.hand_over();
            assert!(
                matches!(
                    WARM.lock().unwrap().as_ref().and_then(|w| w.kept.as_ref()),
                    Some(Kept::Activated { .. })
                ),
                "an MFT activated for GPU input kept apart"
            );
            let t = Instant::now();
            let mut enc = MfEncoder::new(settings).unwrap();
            let size = first_ram_picture(&mut enc, (w, h));
            let warm_took = t.elapsed();
            assert_eq!(size, Some((w, h)), "decoded at the session's size");
            assert!(WARM.lock().unwrap().is_none(), "taken over by the session from RAM");
            assert!(enc.fallback.is_none());
            // The same encoder goes on, also at another size.
            let other = (w - 2 * 64, h - 2 * 32);
            assert_eq!(first_ram_picture(&mut enc, other), Some(other), "reconfigured");
            drop(enc);
            let t = Instant::now();
            let mut fresh = MfEncoder::new(settings).unwrap();
            assert_eq!(first_ram_picture(&mut fresh, (w, h)), Some((w, h)));
            eprintln!(
                "{w}x{h} from RAM: first picture {warm_took:?} on the warm-up's MFT, {:?} on its own",
                t.elapsed()
            );
            drop(warm);
        }
    }

    /// The Lenovo's sign-in screen (2026-12-18): a session's encoder that starts
    /// while the warm-up's is still starting waits for it and takes it over
    /// instead of opening a second one next to it, also one that starts at once
    /// (PC-RTX: two at once failed or doubled the NVENC sessions).
    /// Images from RAM and textures from the GPU, the warm-up with GPU input.
    /// Needs a hardware MFT: `--ignored`.
    #[test]
    #[ignore]
    fn a_session_during_the_warm_up_takes_it() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        let settings = EncoderSettings { max_fps: 30, ..EncoderSettings::default() };
        let (w, h) = (1366, 768);
        let delays = [Duration::from_millis(30), Duration::from_millis(330)];
        for (delay, gpu) in delays.into_iter().flat_map(|d| [(d, false), (d, true)]) {
            let t0 = Instant::now();
            let warming = std::thread::spawn(move || {
                let mut warm =
                    crate::select::warm_up(crate::EncoderPlan::HardwareGpu, settings, None).expect("warm-up");
                let ready = t0.elapsed();
                warm.hand_over();
                (warm, ready, t0.elapsed())
            });
            // The session's first picture a moment after the warm-up started.
            std::thread::sleep(delay);
            let t = Instant::now();
            if gpu {
                let device = crate::gpu::create_device().expect("D3D11 device");
                let mut enc = MfEncoder::with_device(settings, GpuDevice(device.clone())).unwrap();
                let (refusals, decoded, size) = encode_like_the_pipeline(&mut enc, &device, (w, h), 1);
                assert!(refusals.is_empty() && decoded == 1 && size == Some((w, h)));
            } else {
                let mut enc = MfEncoder::new(settings).unwrap();
                assert_eq!(first_ram_picture(&mut enc, (w, h)), Some((w, h)));
            }
            let took = t.elapsed();
            let (warm, ready, handed) = warming.join().unwrap();
            let taken = WARM.lock().unwrap().is_none();
            eprintln!(
                "{} session {delay:?} into the warm-up: first picture after {took:?}, warm-up's taken {taken}; warm-up ready at {ready:?}, handed over at {handed:?}",
                if gpu { "GPU" } else { "RAM" }
            );
            // Always waited for: taken if the warm-up was handed over within
            // the wait.
            if handed < delay + PARKING_WAIT {
                assert!(taken, "taken over by the session");
            }
            drop(warm);
        }
    }

    /// Encodes `frames` frames as the capture pipeline does: waits until the
    /// encoder asks for one (`wait_ready`, 100 ms), then gives it a picture at
    /// once (two in turn, a changing desktop), as fast as it takes them: GPU
    /// textures of `device`, or images from RAM. The errors met, and the
    /// pictures out.
    fn burst_like_the_pipeline(
        enc: &mut MfEncoder,
        device: Option<&ID3D11Device>,
        (w, h): (u32, u32),
        frames: u32,
    ) -> (Vec<String>, u32) {
        let data: Vec<Vec<u8>> =
            (0..2u32).map(|k| (0..w * h * 4).map(|i| ((i + k * 97) % 251) as u8).collect()).collect();
        let textures: Vec<GpuTexture> = device
            .map(|device| {
                data.iter().map(|d| GpuTexture(crate::gpu::upload_bgra(device, w, h, d).unwrap())).collect()
            })
            .unwrap_or_default();
        let (mut errors, mut out) = (Vec::new(), 0);
        for i in 0..frames {
            match enc.wait_ready(Duration::from_millis(100)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => panic!("encoder not available: {e:#}"),
            }
            let k = i as usize % 2;
            let encoded = match device {
                Some(_) => enc.encode_texture(&textures[k], (w, h), (w, h), i == 0),
                None => {
                    let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data[k] };
                    enc.encode(&image, i == 0)
                }
            };
            match encoded {
                Ok(Some(_)) => out += 1,
                Ok(None) => {}
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
        (errors, out)
    }

    /// LAB and the Lenovo (2026-12-19): a session's encoder that waited for a
    /// warm-up still in progress and then took its session over got
    /// MF_E_NOTACCEPTING (0xC00D36B5) at once, and at the next burst of
    /// pictures (the desktop changing at a sign-in) failed every frame for
    /// 4-11 s: the MFT's request after the warm-up's picture came ~1.4 ms after
    /// it was kept, after the take-over had stopped its stream, and was counted
    /// as one of the new stream (NUC Quick Sync: 103-121 of 123 frames refused
    /// in 6 of 6 rounds before the fix). Here the session starts 30 ms and
    /// 150 ms into the warm-up (GPU textures on the capture's device, images
    /// from RAM, and images from RAM with the warm-up on the GPU's device: it
    /// then keeps an MFT only activated), waits for it, takes it over and encodes bursts of changing
    /// pictures as the pipeline does: no error, a picture for nearly every
    /// frame. Then a request counted that the MFT does not have (as before the
    /// fix): refused once, given again at the MFT's next request, no error.
    /// Needs a hardware MFT: `--ignored`.
    #[test]
    #[ignore]
    fn a_session_that_waited_for_the_warm_up_encodes_bursts() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        let settings = EncoderSettings { max_fps: 60, ..EncoderSettings::default() };
        let (w, h) = (1366, 768);
        let device = crate::gpu::create_device().expect("D3D11 device");
        let mut failed = Vec::new();
        for round in 0..12u64 {
            let delay = Duration::from_millis(if round % 2 == 0 { 30 } else { 150 });
            // GPU warm-up and session, RAM both, GPU warm-up and RAM session.
            let gpu = round < 4;
            let (plan, shared) = match !(4..8).contains(&round) {
                true => (crate::EncoderPlan::HardwareGpu, Some(GpuDevice(device.clone()))),
                false => (crate::EncoderPlan::Hardware, None),
            };
            let warming = std::thread::spawn(move || {
                let mut warm = crate::select::warm_up(plan, settings, shared).expect("warm-up");
                warm.hand_over();
                warm
            });
            std::thread::sleep(delay);
            let mut enc = match gpu {
                true => MfEncoder::with_device(settings, GpuDevice(device.clone())).unwrap(),
                false => MfEncoder::new(settings).unwrap(),
            };
            let on = gpu.then_some(&device);
            let t = Instant::now();
            let (mut errors, mut out) = burst_like_the_pipeline(&mut enc, on, (w, h), 3);
            let first = t.elapsed();
            let warm = warming.join().unwrap();
            assert!(WARM.lock().unwrap().is_none(), "round {round}: taken over by the session");
            // A pause (the desktop still), then bursts (it changes); before
            // the last one a request counted that the MFT does not have.
            for burst in 0..3 {
                std::thread::sleep(Duration::from_millis(400));
                if burst == 2 {
                    enc.session.as_mut().expect("a session").need_input += 2;
                }
                let (e, o) = burst_like_the_pipeline(&mut enc, on, (w, h), 40);
                errors.extend(e);
                out += o;
            }
            eprintln!(
                "round {round}, {} session {delay:?} into the warm-up: first 3 frames in {first:?}, {out} pictures out of 123, {} errors",
                if gpu {
                    "GPU"
                } else if round < 8 {
                    "RAM"
                } else {
                    "RAM (GPU warm-up)"
                },
                errors.len()
            );
            assert!(enc.fallback.is_none());
            if !errors.is_empty() || out < 100 {
                failed.push(format!(
                    "round {round}: {} errors ({:?}), {out} pictures",
                    errors.len(),
                    errors.first()
                ));
            }
            drop(enc);
            drop(warm);
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }

    /// The step-down after a size refusal on a real MFT: NVIDIA's takes at most 4096
    /// on a side and answers MF_E_UNSUPPORTED_D3D_TYPE beyond it (PC-RTX,
    /// 2026-12-14). [`SizeLimit::DEFAULT`] keeps the pipeline within 4096, so the
    /// refusal is reached by widening the limit, as if an MFT took less than it
    /// says: the first session (or the reconfiguration of a running one) is refused,
    /// the limit drops ([`lower_limit`]: 4096 on a side for these), the next frames
    /// are encoded smaller on the same MFT (no OpenH264 fallback) and OpenH264
    /// decodes them. Sizes in NUVIRA_STEPDOWN_SIZES ("4112x2160,5120x1440"), default
    /// below. Needs an MFT that refuses them (NVIDIA; Intel Quick Sync beyond 4096,
    /// e.g. 5120x1440 -> 4096x1152 on the NUC): `--ignored`.
    #[test]
    #[ignore]
    fn refused_size_steps_down_on_the_hardware_encoder() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
        let device = crate::gpu::create_device().expect("D3D11 device");
        let sizes: Vec<(u32, u32)> = std::env::var("NUVIRA_STEPDOWN_SIZES")
            .unwrap_or_else(|_| "4112x2160,4608x2160,5120x1440".into())
            .split(',')
            .map(|s| {
                let (w, h) = s.trim().split_once('x').expect("WxH");
                (w.parse().unwrap(), h.parse().unwrap())
            })
            .collect();
        let wide = SizeLimit::sides(8192, 8192);
        let settings = EncoderSettings { max_fps: 30, ..EncoderSettings::default() };
        for &(w, h) in &sizes {
            // A new session at a refused size.
            let mut enc = MfEncoder::with_device(settings, GpuDevice(device.clone())).expect("hardware MFT");
            eprintln!("--- {w}x{h}, new session on {} ---", enc.device_name());
            enc.limit = wide;
            let t = Instant::now();
            let (refusals, decoded, size) = encode_like_the_pipeline(&mut enc, &device, (w, h), 30);
            let size = size.expect("no picture");
            eprintln!(
                "{w}x{h}: {} refusal(s) {:X?}, then {decoded} frames decoded at {}x{} by {} in {:?}",
                refusals.len(),
                refusals.iter().map(|c| c.0 as u32).collect::<Vec<_>>(),
                size.0,
                size.1,
                enc.name(),
                t.elapsed()
            );
            assert!(!refusals.is_empty(), "{w}x{h} was not refused: nothing stepped down");
            assert!(enc.fallback.is_none(), "went over to OpenH264");
            assert!(enc.max_size().fits(size.0, size.1) && size.0 <= 4096 && size.1 <= 4096);
            assert!(decoded >= 30);

            // A running session asked to grow to a refused size (`reconfigure`).
            let mut enc = MfEncoder::with_device(settings, GpuDevice(device.clone())).expect("hardware MFT");
            enc.limit = wide;
            let (first, decoded_hd, _) = encode_like_the_pipeline(&mut enc, &device, (1920, 1080), 5);
            assert!(first.is_empty() && decoded_hd >= 5, "1080p: {first:?}, {decoded_hd} frames");
            let (refusals, decoded, size) = encode_like_the_pipeline(&mut enc, &device, (w, h), 30);
            let size = size.expect("no picture");
            eprintln!(
                "1920x1080 -> {w}x{h} (reconfigure): {} refusal(s) {:X?}, then {decoded} frames decoded at {}x{} by {}",
                refusals.len(),
                refusals.iter().map(|c| c.0 as u32).collect::<Vec<_>>(),
                size.0,
                size.1,
                enc.name()
            );
            assert!(!refusals.is_empty(), "{w}x{h} was not refused on reconfigure");
            assert!(enc.fallback.is_none(), "went over to OpenH264");
            assert!(decoded >= 30);
        }
    }

    /// Told a lower frame rate, the encoder gives each frame a larger share of the
    /// bitrate (it kept the rate it was opened with: at 30 fps half of the bitrate
    /// was used). Needs a hardware MFT.
    #[test]
    fn the_bitrate_follows_the_frame_rate() {
        let (w, h) = (1280u32, 720u32);
        let settings = EncoderSettings { bitrate_bps: 12_000_000, max_fps: 60, ltr: false };
        let bytes = |fps: Option<u32>| {
            let mut enc = match MfEncoder::new(settings) {
                Ok(enc) => enc,
                Err(e) => {
                    skip(&format!("no hardware encoder ({e:#})"));
                    return None;
                }
            };
            let mut seed = 1u32;
            let mut total = 0;
            for i in 0..90 {
                if i == 5
                    && let Some(fps) = fps
                {
                    enc.set_max_fps(fps);
                }
                // Noise in blocks: more than the bitrate can hold.
                let mut data = vec![0u8; (w * h * 4) as usize];
                for by in 0..h / 8 {
                    for bx in 0..w / 8 {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        for y in 0..8 {
                            let at = (((by * 8 + y) * w + bx * 8) * 4) as usize;
                            data[at..at + 32].fill((seed >> 24) as u8);
                        }
                    }
                }
                let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
                if let Some(frame) = enc.encode(&image, i == 0).unwrap()
                    && i >= 30
                {
                    total += frame.data.len();
                }
            }
            assert!(enc.fallback.is_none());
            Some(total)
        };
        let (Some(at60), Some(at30)) = (bytes(None), bytes(Some(30))) else { return };
        eprintln!("60 frames of noise: {at60} bytes at 60 fps, {at30} at 30 fps");
        assert!(at30 as f64 > at60 as f64 * 1.5, "{at60} -> {at30}");
    }

    /// An output that comes too late is given back at the next call, and the
    /// pictures after it are again the ones given, not one behind. Needs a hardware
    /// MFT.
    #[test]
    fn a_late_output_leaves_no_picture_behind() {
        let mut enc = match MfEncoder::new(EncoderSettings::default()) {
            Ok(enc) => enc,
            Err(e) => {
                skip(&format!("no hardware encoder ({e:#})"));
                return;
            }
        };
        let (w, h) = (640u32, 360u32);
        let mut decoder = crate::OpenH264Decoder::new().unwrap();
        // The grey of the picture that comes out when a grey one is given.
        let mut give = |enc: &mut MfEncoder, grey: u8, key: bool| {
            let data = vec![grey; (w * h * 4) as usize];
            let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
            let frame = enc.encode(&image, key).unwrap()?;
            let yuv = crate::VideoDecoder::decode(&mut decoder, &frame.data).unwrap().expect("picture");
            Some(yuv.y[(w * h / 2 + w / 2) as usize])
        };
        let luma = |grey: u8| 16 + (u32::from(grey) * 219 / 255) as u8;
        let near = |got: Option<u8>, grey: u8| {
            assert!(got.is_some_and(|y| y.abs_diff(luma(grey)) <= 8), "{got:?}, not {}", luma(grey));
        };
        near(give(&mut enc, 20, true), 20);
        near(give(&mut enc, 50, false), 50);
        enc.output_timeout = Duration::ZERO;
        let late = give(&mut enc, 80, false);
        enc.output_timeout = Duration::from_secs(2);
        assert_eq!(late, None, "no output at once");
        std::thread::sleep(Duration::from_millis(200));
        near(give(&mut enc, 110, false), 80);
        for grey in [140, 170, 200, 230] {
            near(give(&mut enc, grey, false), grey);
        }
    }

    #[test]
    fn finds_sps() {
        assert!(has_sps(&[0, 0, 0, 1, 0x67, 1, 2]));
        assert!(!has_sps(&[0, 0, 0, 1, 0x65, 1, 2]));
    }
}
