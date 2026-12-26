//! Video encoding and decoding.
//!
//! The rest of the client sees only the [`VideoEncoder`] and [`VideoDecoder`] traits:
//! - `mf`: H.264 with the graphics card's encoder through Media Foundation (Windows);
//! - `mfdec`: H.264 decoding on the graphics card through Media Foundation (Windows, opt-in);
//! - `vt`: H.264 with VideoToolbox (macOS);
//! - `openh264`: software H.264, available everywhere (fallback);
//! - `vaapi`: H.264 with VA-API, Intel and AMD graphics cards (Linux);
//! - `nvenc`: H.264 with NVENC, NVIDIA graphics cards (Linux; preferred to VA-API);
//! - `vaapi::dec`: H.264 decoding with VA-API (Linux, opt-in), its syntax parsed
//!   by `h264`;
//!
//! Intermediate format: YUV 4:2:0 BT.601 limited range (I420 for OpenH264,
//! NV12 for hardware encoders), see [`convert`].

pub mod convert;
#[cfg(windows)]
pub mod gpu;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod h264;
#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod mfdec;
#[cfg(target_os = "linux")]
mod nvenc;
#[cfg(target_os = "linux")]
#[rustfmt::skip]
#[allow(dead_code)]
mod nvenc_layout;
mod openh264;
mod select;
#[cfg(target_os = "linux")]
mod vaapi;
#[cfg(target_os = "macos")]
mod vt;
#[cfg(target_os = "macos")]
mod vtdec;

#[cfg(windows)]
pub use crate::mf::{MfEncoder, hardware_encoders};
#[cfg(windows)]
pub use crate::mfdec::{MfDecoder, SharedSurface};
#[cfg(target_os = "linux")]
pub use crate::nvenc::NvencEncoder;
pub use crate::openh264::{OpenH264Decoder, OpenH264Encoder};
#[cfg(target_os = "linux")]
pub use crate::vaapi::{VaapiDecoder, VaapiEncoder};
#[cfg(target_os = "macos")]
pub use crate::vt::VtEncoder;
#[cfg(target_os = "macos")]
pub use crate::vtdec::{DecodedSurface, VtDecoder};

/// BGRA image to encode (as it comes from capture).
pub struct BgraImage<'a> {
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: usize,
    pub data: &'a [u8],
}

#[derive(Default)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Kept as long-term reference in this slot (see [`EncoderSettings::ltr`]).
    pub ltr_mark: Option<u8>,
    /// Encoded referring only to the long-term reference in this slot.
    pub ltr_ref: Option<u8>,
}

/// Decoded I420 image with packed planes (stride = plane width).
#[derive(Default)]
pub struct YuvFrame {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// macOS, decoded by VideoToolbox for a renderer that draws it as it is: the
    /// picture stays in this IOSurface (NV12) and the planes above are empty
    /// ([`YuvFrame::with_planes`] reads them when needed).
    #[cfg(target_os = "macos")]
    pub surface: Option<std::sync::Arc<DecodedSurface>>,
    /// Windows, decoded by Media Foundation for a Direct3D 12 renderer: the
    /// picture is in this shared NV12 texture and the planes above are empty.
    #[cfg(windows)]
    pub shared: Option<std::sync::Arc<SharedSurface>>,
}

impl YuvFrame {
    /// The frame with its planes in RAM: itself, or read from its surface.
    pub fn with_planes(&self) -> std::borrow::Cow<'_, YuvFrame> {
        #[cfg(target_os = "macos")]
        if self.y.is_empty()
            && let Some(surface) = &self.surface
        {
            let mut frame = YuvFrame::default();
            surface.read(&mut frame);
            return std::borrow::Cow::Owned(frame);
        }
        #[cfg(windows)]
        if self.y.is_empty()
            && let Some(shared) = &self.shared
        {
            let mut frame = YuvFrame::default();
            if let Err(e) = shared.read(&mut frame) {
                tracing::debug!("decoded texture not read: {e:#}");
            }
            return std::borrow::Cow::Owned(frame);
        }
        std::borrow::Cow::Borrowed(self)
    }
}

impl Clone for YuvFrame {
    fn clone(&self) -> Self {
        Self {
            width: self.width,
            height: self.height,
            y: self.y.clone(),
            u: self.u.clone(),
            v: self.v.clone(),
            #[cfg(target_os = "macos")]
            surface: self.surface.clone(),
            #[cfg(windows)]
            shared: self.shared.clone(),
        }
    }
}

/// Decoders give pictures that stay on the GPU (macOS: VideoToolbox's
/// IOSurfaces), set by a renderer that draws them as they are. Process-wide: one
/// viewer window per process.
static NATIVE_FRAMES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_native_frames(on: bool) {
    NATIVE_FRAMES.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn native_frames() -> bool {
    NATIVE_FRAMES.load(std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy)]
pub struct EncoderSettings {
    pub bitrate_bps: u32,
    pub max_fps: u32,
    /// Long-term reference frames ([`LTR_SLOTS`]): after a loss the next frame can
    /// refer to one the viewer has instead of being a keyframe. Only encoders that
    /// support them use it (see [`VideoEncoder::use_ltr`]).
    pub ltr: bool,
}

impl Default for EncoderSettings {
    fn default() -> Self {
        Self { bitrate_bps: 8_000_000, max_fps: 60, ltr: false }
    }
}

/// Long-term reference slots, with [`EncoderSettings::ltr`].
pub const LTR_SLOTS: u8 = 2;

/// The largest picture an encoder takes ([`VideoEncoder::max_size`]): its longer
/// side, its shorter side (so an upright screen gets the same rule), its area in
/// pixels and its area in 16x16 macroblocks (the picture rounded up to them, as the
/// H.264 levels count it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeLimit {
    pub long_side: u32,
    pub short_side: u32,
    pub area: u64,
    pub macroblocks: u32,
}

/// Macroblocks of H.264 level 5.1 and 5.2 (MaxFS): OpenH264, every viewer's default
/// decoder, refuses a larger picture ("OpenH264 decoding" at every frame), whatever
/// level the encoder writes: 3360x2808 (36,960) was refused, 3344x2816 (36,784)
/// decoded (Media Foundation on Intel UHD, 2026-12-03).
pub const LEVEL_5_MACROBLOCKS: u32 = 36_864;

/// Macroblocks per second of H.264 level 5.2 (MaxMBPS). A hardware encoder that
/// picks the level itself goes to 6.0 above it, which OpenH264 does not decode:
/// NVIDIA's Media Foundation encoder wrote level 6.0 for 3840x2400 at 60 fps and
/// the viewer got no picture at all (PC-RTX, 2026-12-14).
pub const LEVEL_5_2_MACROBLOCKS_PER_SECOND: u32 = 2_073_600;

/// Macroblocks of a `width` x `height` picture.
pub fn macroblocks(width: u32, height: u32) -> u32 {
    width.div_ceil(16) * height.div_ceil(16)
}

impl SizeLimit {
    /// H.264 level 5.1 (36 864 macroblocks, 4096x2304) and 4096 on a side: the
    /// hardware encoders' limit. All the screens side by side go beyond it (two 4K
    /// screens, or a Mac's screens at the Retina scale: 6400x2160 was refused by
    /// VideoToolbox, which then failed every frame). The macroblocks count too: a
    /// 4K screen above a 1080p one ("All", 3840x3240) became 3344x2822, within the
    /// area in pixels but 36,993 macroblocks, which OpenH264 refused.
    pub const DEFAULT: Self = Self::sides(4096, 4096)
        .with_area(LEVEL_5_MACROBLOCKS as u64 * 256)
        .with_macroblocks(LEVEL_5_MACROBLOCKS);
    /// OpenH264 (the `openh264` crate's own check, before the library's): 3840x2160,
    /// or 2160x3840 upright.
    pub const OPENH264: Self = Self::sides(3840, 2160);

    /// `long` x `short` (area: their product).
    pub const fn sides(long: u32, short: u32) -> Self {
        Self {
            long_side: long,
            short_side: short,
            area: long as u64 * short as u64,
            macroblocks: long.div_ceil(16) * short.div_ceil(16),
        }
    }

    const fn with_area(self, area: u64) -> Self {
        Self { area, ..self }
    }

    const fn with_macroblocks(self, macroblocks: u32) -> Self {
        Self { macroblocks, ..self }
    }

    /// This limit for `fps` frames per second: no more macroblocks than level 5.2
    /// allows at that rate (34,560 at 60 fps, which is 4096x2160; unchanged at 30).
    pub fn at_fps(self, fps: u32) -> Self {
        let macroblocks = (LEVEL_5_2_MACROBLOCKS_PER_SECOND / fps.max(1)).min(self.macroblocks);
        Self { macroblocks, area: self.area.min(u64::from(macroblocks) * 256), ..self }
    }

    /// Does a `width` x `height` picture fit?
    pub fn fits(&self, width: u32, height: u32) -> bool {
        width.max(height) <= self.long_side
            && width.min(height) <= self.short_side
            && u64::from(width) * u64::from(height) <= self.area
            && macroblocks(width, height) <= self.macroblocks
    }
}

/// Size at which a `width` x `height` screen is encoded for a viewer area `view`
/// (width, height; 0 = full size) by an encoder that takes up to `limit`: reduced to
/// fit both, aspect kept, even sizes; never larger than the screen.
pub fn encoded_size(width: u32, height: u32, (vw, vh): (u32, u32), limit: SizeLimit) -> (u32, u32) {
    let (long, short) = (width.max(height).max(1), width.min(height).max(1));
    let fit_limit = (f64::from(limit.long_side) / f64::from(long))
        .min(f64::from(limit.short_side) / f64::from(short))
        .min((limit.area as f64 / (f64::from(width) * f64::from(height)).max(1.0)).sqrt());
    if (vw == 0 || vh == 0 || (vw >= width && vh >= height))
        && fit_limit >= 1.0
        && macroblocks(width, height) <= limit.macroblocks
    {
        return (width, height);
    }
    let mut scale = fit_limit.min(1.0);
    if vw > 0 && vh > 0 {
        scale = scale.min(f64::from(vw) / f64::from(width)).min(f64::from(vh) / f64::from(height));
    }
    let fit = |scale: f64, n: u32| (((f64::from(n) * scale).round() as u32) & !1).max(64).min(n);
    // Rounded up to macroblocks a picture within the area can still have too many
    // of them: a little smaller until it fits.
    loop {
        let size = (fit(scale, width), fit(scale, height));
        if macroblocks(size.0, size.1) <= limit.macroblocks || size.0.min(size.1) <= 64 {
            return size;
        }
        scale *= 0.995;
    }
}

/// Process-wide: one encoder pipeline at a time (see [`dmabuf_import_modifiers`]).
#[cfg(target_os = "linux")]
static DMABUF_MODIFIERS: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());

/// The DMA-BUF layouts (DRM format modifiers) a VA-API encoder of this process
/// imports, in order of preference: the GPU's own tiled one first when its driver
/// can (set by the encoder test at start), then linear. Empty: no import (any
/// other encoder would read DMA-BUFs back from the GPU's memory, which is slow on
/// graphics cards with memory of their own), so the capture stays in shared
/// memory.
#[cfg(target_os = "linux")]
pub fn dmabuf_import_modifiers() -> Vec<u64> {
    DMABUF_MODIFIERS.lock().expect("modifiers").clone()
}

#[cfg(target_os = "linux")]
pub(crate) fn set_dmabuf_import_modifiers(modifiers: Vec<u64>) {
    *DMABUF_MODIFIERS.lock().expect("modifiers") = modifiers;
}

/// A picture in a DMA-BUF (Linux), as the compositor shares it: one plane of a
/// 32-bit RGB format.
#[cfg(target_os = "linux")]
pub struct DmaBufImage {
    pub fd: std::os::fd::RawFd,
    pub width: u32,
    pub height: u32,
    /// DRM fourcc (XRGB8888, ARGB8888, XBGR8888, ABGR8888).
    pub drm_format: u32,
    pub modifier: u64,
    pub offset: u32,
    pub stride: u32,
    pub size: u32,
}

pub trait VideoEncoder: Send {
    fn name(&self) -> &'static str;

    /// Encodes an image. `None` if the encoder decides to skip the frame.
    fn encode(&mut self, image: &BgraImage, force_keyframe: bool) -> anyhow::Result<Option<EncodedFrame>>;

    /// Encodes a frame already on the GPU (only encoders with [`accepts_textures`](Self::accepts_textures)):
    /// `input` is the size of the texture, `output` the size to encode (smaller = scaled down).
    #[cfg(windows)]
    fn encode_texture(
        &mut self,
        _texture: &gpu::GpuTexture,
        _input: (u32, u32),
        _output: (u32, u32),
        _force_keyframe: bool,
    ) -> anyhow::Result<Option<EncodedFrame>> {
        anyhow::bail!("this encoder does not accept GPU textures")
    }

    /// The encoder wants frames as GPU textures instead of in RAM.
    fn accepts_textures(&self) -> bool {
        false
    }

    /// The largest picture it takes now: the caller encodes larger screens reduced
    /// to it ([`encoded_size`]). It can shrink during a session (a hardware encoder
    /// that refused a size, or one that went over to OpenH264).
    fn max_size(&self) -> SizeLimit {
        SizeLimit::DEFAULT
    }

    /// Encodes `image` reduced to `size`, scaling it itself (on the GPU) with the
    /// same result as [`convert::scale_bgra`]. `None` when it cannot: the caller
    /// scales the image on the CPU and calls [`encode`](Self::encode).
    fn encode_scaled(
        &mut self,
        _image: &BgraImage,
        _size: (u32, u32),
        _force_keyframe: bool,
    ) -> Option<anyhow::Result<Option<EncodedFrame>>> {
        None
    }

    /// macOS: encodes a captured `CVPixelBuffer` (on the GPU) of size `input` at
    /// size `output` with no copy through RAM (VideoToolbox). `None`: this
    /// encoder does not take them (the caller reads it into RAM).
    #[cfg(target_os = "macos")]
    fn encode_pixel_buffer(
        &mut self,
        _buffer: *mut std::ffi::c_void,
        _input: (u32, u32),
        _output: (u32, u32),
        _force_keyframe: bool,
    ) -> Option<anyhow::Result<Option<EncodedFrame>>> {
        None
    }

    /// Encodes a picture left in a DMA-BUF, reduced to `size`, with no copy through
    /// RAM (VA-API with video processing). `None` when it cannot: the caller reads
    /// the buffer into RAM and calls [`encode`](Self::encode).
    #[cfg(target_os = "linux")]
    fn encode_dmabuf(
        &mut self,
        _image: &DmaBufImage,
        _size: (u32, u32),
        _force_keyframe: bool,
    ) -> Option<anyhow::Result<Option<EncodedFrame>>> {
        None
    }

    /// Changes the bitrate during the session (adaptive bitrate).
    fn set_bitrate(&mut self, _bps: u32) {}

    /// Changes the most frames per second given to it during the session (the quality
    /// chosen by the viewer): the share of the bitrate each frame gets follows it.
    fn set_max_fps(&mut self, _fps: u32) {}

    /// The next frame is kept as long-term reference in `slot` (replacing the one
    /// there). `false` if the encoder has no long-term references.
    fn mark_ltr(&mut self, _slot: u8) -> bool {
        false
    }

    /// The next frame refers only to the long-term reference in `slot` (recovery
    /// after a loss, instead of a keyframe). `false` if the encoder cannot.
    fn use_ltr(&mut self, _slot: u8) -> bool {
        false
    }

    /// Waits (at most `timeout`) until the encoder can take a frame right away.
    /// The caller can then pick the most recent image only when needed, instead
    /// of letting it age inside `encode`. `true` if it is ready.
    fn wait_ready(&mut self, _timeout: std::time::Duration) -> anyhow::Result<bool> {
        Ok(true)
    }
}

pub trait VideoDecoder: Send {
    fn name(&self) -> &'static str;

    /// Decodes a frame. `None` if the decoder has no image to show yet.
    fn decode(&mut self, data: &[u8]) -> anyhow::Result<Option<&YuvFrame>>;
}

/// Which encoder to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderChoice {
    /// The fastest of hardware and software, tried at start-up.
    #[default]
    Auto,
    Hardware,
    Software,
}

/// How to encode, decided once per process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderPlan {
    /// OpenH264 on the CPU.
    Software,
    /// Graphics card encoder, image passed through RAM.
    Hardware,
    /// Graphics card encoder, image staying on the GPU from capture onwards.
    HardwareGpu,
}

/// Graphics device shared between capture and encoder (Windows only).
#[cfg(not(windows))]
#[derive(Clone)]
pub struct GpuDevice(());
#[cfg(windows)]
pub use gpu::{GpuDevice, GpuTexture};

/// Turns the user's choice into a plan. With `Auto` it tries the available encoders
/// (about two seconds, only once: better called at start-up).
pub fn plan_encoder(choice: EncoderChoice, settings: EncoderSettings) -> EncoderPlan {
    match choice {
        EncoderChoice::Auto => select::auto_plan(settings),
        EncoderChoice::Hardware if cfg!(windows) => EncoderPlan::HardwareGpu,
        EncoderChoice::Hardware => EncoderPlan::Hardware,
        EncoderChoice::Software => EncoderPlan::Software,
    }
}

/// [`plan_encoder`], with the automatic choice kept in `file` between processes
/// of the same program on the same graphics card and driver (Windows; elsewhere
/// the test runs every time).
pub fn plan_encoder_kept(
    choice: EncoderChoice,
    settings: EncoderSettings,
    file: &std::path::Path,
) -> EncoderPlan {
    match choice {
        EncoderChoice::Auto => select::kept_auto_plan(settings, file),
        other => plan_encoder(other, settings),
    }
}

/// Starts `plan`'s encoder once and encodes a picture, so that the next one of
/// this process starts quicker (see `select::warm_up`); the encoder is
/// returned, to be kept a while. On Windows the first hardware encoder created
/// meanwhile takes over its session instead of opening another one.
/// `make_device` (Windows, called with `HardwareGpu` only): the D3D11 device the
/// session's capture takes too (`nuvira_capture::warm_device`): the warm-up
/// encodes on it and its whole session is kept for a session on that device,
/// its device manager set. It is made once a session's encoder that starts
/// meanwhile waits for the warm-up (a session's capture waits for the device
/// itself).
pub fn warm_up_encoder(
    plan: EncoderPlan,
    settings: EncoderSettings,
    make_device: impl FnOnce() -> Option<GpuDevice>,
) -> anyhow::Result<WarmEncoder> {
    select::warm_up_with(plan, settings, make_device)
}

/// What [`warm_up_encoder`] started, kept while this lives.
pub struct WarmEncoder {
    encoder: Option<Box<dyn VideoEncoder>>,
    /// Windows: the hardware encoder, until [`WarmEncoder::hand_over`].
    #[cfg(windows)]
    mf: Option<MfEncoder>,
    /// Windows: a session's encoder starting before [`WarmEncoder::hand_over`]
    /// is done waits for it (`mf::Parking`).
    #[cfg(windows)]
    parking: Option<mf::Parking>,
}

impl WarmEncoder {
    /// Windows: what the hardware encoder started is kept for the first encoder
    /// of a session to take over (`mf::park_warm`: its session, or with GPU input
    /// another MFT activated, 0.1-0.2 s more), which then starts in 0.1-0.2 s
    /// instead of 0.35 (NUC) and more at a sign-in. Elsewhere nothing changes.
    /// A session's encoder that starts while this runs waits for it (at most
    /// 0.3 s) instead of opening another hardware encoder.
    pub fn hand_over(&mut self) {
        #[cfg(windows)]
        if let Some(encoder) = self.mf.take()
            && let Err(e) = mf::park_warm(encoder)
        {
            tracing::info!("the warm-up's hardware encoder not kept for the first session: {e:#}");
        }
        #[cfg(windows)]
        drop(self.parking.take());
    }
}

impl Drop for WarmEncoder {
    fn drop(&mut self) {
        self.encoder = None;
        #[cfg(windows)]
        drop(self.parking.take());
        #[cfg(windows)]
        if mf::release_warm() {
            tracing::debug!("what the warm-up's hardware encoder left was not taken: let go");
        }
    }
}

/// Creates the plan's encoder. `HardwareGpu` needs the capture device; without
/// it, input from RAM is used instead.
pub fn create_encoder(
    plan: EncoderPlan,
    settings: EncoderSettings,
    gpu: Option<GpuDevice>,
) -> anyhow::Result<Box<dyn VideoEncoder>> {
    match plan {
        #[cfg(windows)]
        EncoderPlan::Hardware | EncoderPlan::HardwareGpu => {
            let enc = match (plan, gpu) {
                (EncoderPlan::HardwareGpu, Some(device)) => MfEncoder::with_device(settings, device)?,
                _ => MfEncoder::new(settings)?,
            };
            tracing::info!("hardware encoder: {}", enc.device_name());
            Ok(Box::new(enc))
        }
        #[cfg(target_os = "macos")]
        EncoderPlan::Hardware | EncoderPlan::HardwareGpu => {
            let _ = gpu;
            Ok(Box::new(VtEncoder::new(settings, true)?))
        }
        // NVENC where there is an NVIDIA card with its driver, else VA-API;
        // `NUVIRA_HW_ENCODER=vaapi` or `nvenc` keeps to one.
        #[cfg(target_os = "linux")]
        EncoderPlan::Hardware | EncoderPlan::HardwareGpu => {
            let _ = gpu;
            let only = std::env::var("NUVIRA_HW_ENCODER").unwrap_or_default();
            let nvenc_error = if only == "vaapi" {
                None
            } else {
                match NvencEncoder::new(settings) {
                    Ok(enc) => {
                        tracing::info!("hardware encoder: NVENC on {}", enc.device_name());
                        return Ok(Box::new(enc));
                    }
                    Err(e) if only == "nvenc" => return Err(e),
                    Err(e) => Some(e),
                }
            };
            match VaapiEncoder::new(settings) {
                Ok(enc) => Ok(Box::new(enc)),
                Err(e) => match nvenc_error {
                    Some(nv) => Err(anyhow::anyhow!("NVENC: {nv:#}; VA-API: {e:#}")),
                    None => Err(e),
                },
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        EncoderPlan::Hardware | EncoderPlan::HardwareGpu => {
            let _ = gpu;
            anyhow::bail!("hardware encoder not available on this system yet")
        }
        EncoderPlan::Software => Ok(Box::new(OpenH264Encoder::new(settings)?)),
    }
}

/// H.264 decoder for this system: OpenH264, or the graphics card's with
/// `NUVIRA_DECODER=hardware` (see the `mfdec`, `vtdec` and `vaapi::dec` modules). On Windows
/// its pictures stay on the GPU when the renderer asked for them
/// ([`set_native_frames`]).
pub fn best_decoder() -> anyhow::Result<Box<dyn VideoDecoder>> {
    #[cfg(windows)]
    if std::env::var("NUVIRA_DECODER").as_deref() == Ok("hardware") {
        let decoder = if native_frames() { MfDecoder::native() } else { MfDecoder::new() };
        match decoder {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => tracing::info!("hardware decoder not available ({e:#}): OpenH264"),
        }
    }
    // macOS, on request: VideoToolbox, its IOSurfaces drawn as they are when the
    // renderer is Metal, read into RAM otherwise. Not the default: on a Mac mini
    // M1 a 1080p 60 fps session took the same CPU and latency as OpenH264 (see
    // `vtdec`).
    #[cfg(target_os = "macos")]
    if std::env::var("NUVIRA_DECODER").as_deref() == Ok("hardware") {
        let decoder = if native_frames() { VtDecoder::native() } else { VtDecoder::new() };
        match decoder {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => tracing::info!("hardware decoder not available ({e:#}): OpenH264"),
        }
    }
    // Linux, on request: VA-API, the picture read back into RAM for either
    // renderer. Not the default (see `vaapi::dec` for the measurements).
    #[cfg(target_os = "linux")]
    if std::env::var("NUVIRA_DECODER").as_deref() == Ok("hardware") {
        match VaapiDecoder::new() {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => tracing::info!("hardware decoder not available ({e:#}): OpenH264"),
        }
    }
    software_decoder()
}

/// OpenH264, also the fallback when the hardware decoder fails during a session.
pub fn software_decoder() -> anyhow::Result<Box<dyn VideoDecoder>> {
    Ok(Box::new(OpenH264Decoder::new()?))
}

#[cfg(test)]
mod size_limit_tests {
    use super::*;

    /// At 60 fps level 5.2 allows 4096x2160 at most (NVIDIA's MFT wrote level 6.0
    /// for 3840x2400 there); at 30 fps the plain limit stays.
    #[test]
    fn the_limit_follows_the_frame_rate() {
        let at60 = SizeLimit::DEFAULT.at_fps(60);
        assert_eq!(at60.macroblocks, 34_560);
        assert!(at60.fits(4096, 2160));
        assert!(at60.fits(3840, 2160));
        assert!(!at60.fits(3840, 2400));
        assert!(!at60.fits(4096, 2304));
        assert_eq!(SizeLimit::DEFAULT.at_fps(30), SizeLimit::DEFAULT);
        assert_eq!(SizeLimit::DEFAULT.at_fps(0).macroblocks, LEVEL_5_MACROBLOCKS);
        let (w, h) = encoded_size(3840, 2400, (0, 0), at60);
        assert!(at60.fits(w, h), "{w}x{h}");
        assert!(macroblocks(w, h) * 60 <= LEVEL_5_2_MACROBLOCKS_PER_SECOND);
    }
}
