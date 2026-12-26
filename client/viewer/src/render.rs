//! Displaying I420 frames with wgpu.
//!
//! The three planes Y, U, V are uploaded as R8 textures and converted to RGB by
//! the shader (BT.601, limited range). The image is fitted to the window keeping
//! its proportions, or shown at its real size (1:1) and panned with the mouse.
//!
//! When the image is shrunk each window pixel averages several samples spread over
//! the source pixels it covers: a single bilinear sample skips pixels and thin text
//! (1-pixel strokes) breaks up. Measured case: a 1280x1024 screen on a 1366x768
//! laptop, shrunk to 75%.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nuvira_codec::YuvFrame;
use winit::window::Window;

const SHADER: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    // Triangle covering the whole viewport.
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var out: VsOut;
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;

struct Params {
    // Part of the image shown (texture coordinates of the corners).
    uv0: vec2<f32>,
    uv1: vec2<f32>,
    // Size of one window pixel in texture coordinates.
    pixel: vec2<f32>,
    // Samples per side averaged for each window pixel (1 = no shrinking).
    taps: u32,
    // The chroma is one interleaved plane (NV12, in tex_u's red and green).
    nv12: u32,
    // The remote pointer drawn on top: its rectangle in the image (0..1), the
    // part of its texture it fills, on or off.
    cur0: vec2<f32>,
    cur1: vec2<f32>,
    cur_scale: vec2<f32>,
    cur_on: u32,
    _pad2: u32,
};
@group(0) @binding(4) var<uniform> params: Params;
@group(0) @binding(5) var tex_cursor: texture_2d<f32>;

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let uv = mix(params.uv0, params.uv1, in.uv);
    var yuv = vec3<f32>(0.0);
    let n = max(params.taps, 1u);
    for (var i = 0u; i < n; i++) {
        for (var j = 0u; j < n; j++) {
            let offset = (vec2<f32>(f32(i), f32(j)) + 0.5) / f32(n) - 0.5;
            let at = uv + offset * params.pixel;
            yuv += vec3<f32>(
                textureSampleLevel(tex_y, samp, at, 0.0).r,
                textureSampleLevel(tex_u, samp, at, 0.0).r,
                select(
                    textureSampleLevel(tex_v, samp, at, 0.0).r,
                    textureSampleLevel(tex_u, samp, at, 0.0).g,
                    params.nv12 == 1u,
                ),
            );
        }
    }
    yuv /= f32(n * n);
    let y = (yuv.x - 16.0 / 255.0) * 1.164383;
    let u = yuv.y - 0.5;
    let v = yuv.z - 0.5;
    var rgb = clamp(vec3<f32>(
        y + 1.596027 * v,
        y - 0.391762 * u - 0.812968 * v,
        y + 2.017232 * u,
    ), vec3<f32>(0.0), vec3<f32>(1.0));
    if (params.cur_on == 1u) {
        let t = (uv - params.cur0) / (params.cur1 - params.cur0);
        if (all(t >= vec2<f32>(0.0)) && all(t < vec2<f32>(1.0))) {
            let c = textureSampleLevel(tex_cursor, samp, t * params.cur_scale, 0.0);
            rgb = mix(rgb, c.rgb, c.a);
        }
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

/// Rectangle the image takes in the window, in physical pixels. At real size it
/// can be larger than the window and start before it (negative `x`/`y`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Viewport {
    /// Normalised 0..1 position in the image, if the point falls inside it: 0 is
    /// the first pixel, 1 the last, as every agent reads it (`x * (width - 1)`).
    /// Divided by the width, the last pixel was out of reach and, at real size,
    /// half of the screen got the pixel before the one under the mouse (seen at
    /// KDE's sign-in screen: 641 → 640, 1279 → 1278).
    pub fn normalize(&self, px: f64, py: f64) -> Option<(f32, f32)> {
        if self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        let (x, y) = (px as f32 - self.x, py as f32 - self.y);
        if !(0.0..=self.width).contains(&x) || !(0.0..=self.height).contains(&y) {
            return None;
        }
        Some(((x / (self.width - 1.0).max(1.0)).min(1.0), (y / (self.height - 1.0).max(1.0)).min(1.0)))
    }

    /// Part inside a `sw`x`sh` window: the visible rectangle and the matching
    /// texture coordinates (top-left and bottom-right corners).
    pub fn visible(&self, sw: u32, sh: u32) -> Option<(Viewport, [f32; 2], [f32; 2])> {
        let x0 = self.x.max(0.0);
        let y0 = self.y.max(0.0);
        let x1 = (self.x + self.width).min(sw as f32);
        let y1 = (self.y + self.height).min(sh as f32);
        if self.width <= 0.0 || self.height <= 0.0 || x1 <= x0 || y1 <= y0 {
            return None;
        }
        let u = |x: f32| (x - self.x) / self.width;
        let v = |y: f32| (y - self.y) / self.height;
        Some((Viewport { x: x0, y: y0, width: x1 - x0, height: y1 - y0 }, [u(x0), v(y0)], [u(x1), v(y1)]))
    }
}

/// The remote pointer's image (RGBA, not premultiplied).
#[derive(Debug, Clone)]
pub struct CursorShape {
    pub serial: u32,
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub rgba: Arc<Vec<u8>>,
}

/// The remote pointer drawn on the image: its shape and its rectangle in the
/// image, as fractions of it (left, top, width, height).
#[derive(Debug, Clone)]
pub struct CursorOverlay {
    pub shape: CursorShape,
    pub rect: [f32; 4],
}

/// Largest pointer image (side, in pixels).
const CURSOR_TEXTURE: u32 = 256;

/// How the image is placed in the window.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct View {
    /// Real size (1:1) instead of fitting the window.
    pub actual: bool,
    /// At real size, which part is shown when the image is larger than the window:
    /// 0..1 per axis, from the mouse position (left edge → left side of the image).
    pub pan: (f32, f32),
}

/// Logs at trace level how long the block it lives in takes.
struct TraceTime(&'static str, std::time::Instant);

impl Drop for TraceTime {
    fn drop(&mut self) {
        tracing::trace!(elapsed = ?self.1.elapsed(), "{}", self.0);
    }
}

/// Graphics APIs tried in turn: the native one of each system, then OpenGL only when
/// the GPU renderer is forced (`NUVIRA_RENDERER=gpu`). A renderer reached through
/// OpenGL is refused in favour of the CPU one in every other case, so building it would
/// only cost time (about 4.3 s on an Intel HD Graphics 2500, mostly in tearing it down)
/// and load the Intel OpenGL driver (ig9icd64.dll), which sometimes crashes when the
/// process exits. One at a time, because enumerating a backend loads its drivers. On
/// Windows Vulkan is excluded: some Intel drivers crash already at enumeration.
/// `WGPU_BACKEND` (e.g. `vulkan`, `gl`) still allows forcing one.
fn native_backends(gl: bool) -> &'static [wgpu::Backends] {
    if cfg!(windows) {
        if gl { &[wgpu::Backends::DX12, wgpu::Backends::GL] } else { &[wgpu::Backends::DX12] }
    } else if cfg!(target_os = "macos") {
        &[wgpu::Backends::METAL]
    } else if gl {
        &[wgpu::Backends::VULKAN, wgpu::Backends::GL]
    } else {
        &[wgpu::Backends::VULKAN]
    }
}

/// Whether `NUVIRA_RENDERER=gpu` forces the GPU renderer, OpenGL included.
fn gpu_forced() -> bool {
    std::env::var("NUVIRA_RENDERER").ok().as_deref() == Some("gpu")
}

/// Where the `fw`x`fh` image goes in the `sw`x`sh` window.
pub fn place(fw: u32, fh: u32, sw: u32, sh: u32, view: View) -> Viewport {
    if !view.actual {
        return fit(fw, fh, sw, sh);
    }
    // Centred if it fits, otherwise moved by the pan.
    let axis = |f: u32, s: u32, pan: f32| {
        let (f, s) = (f as f32, s as f32);
        if f <= s { ((s - f) / 2.0).floor() } else { -((f - s) * pan.clamp(0.0, 1.0)).round() }
    };
    Viewport { x: axis(fw, sw, view.pan.0), y: axis(fh, sh, view.pan.1), width: fw as f32, height: fh as f32 }
}

/// Samples per side to average when `fw` image pixels go into `vw` window pixels.
pub fn taps(fw: u32, vw: f32) -> u32 {
    if vw <= 0.0 { 1 } else { (fw as f32 / vw).ceil().clamp(1.0, 4.0) as u32 }
}

/// Rectangle in which the `fw`x`fh` image fits into the `sw`x`sh` window
/// keeping its proportions, centred.
pub fn fit(fw: u32, fh: u32, sw: u32, sh: u32) -> Viewport {
    if fw == 0 || fh == 0 {
        return Viewport::default();
    }
    let (sw, sh) = (sw as f32, sh as f32);
    let scale = (sw / fw as f32).min(sh / fh as f32);
    let (w, h) = ((fw as f32 * scale).floor(), (fh as f32 * scale).floor());
    Viewport { x: ((sw - w) / 2.0).floor(), y: ((sh - h) / 2.0).floor(), width: w, height: h }
}

/// Size of the shader's `Params`: six f32 and two u32.
const PARAMS_SIZE: u64 = 64;

/// Size of the staging buffers of `params`.
const STAGING_CHUNK: u64 = 4 * 1024;

/// Bytes per row of a `width`-byte plane row in a staging buffer: rows copied
/// to a texture start at multiples of 256 bytes.
fn padded_row(width: u32) -> u32 {
    width.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
}

/// Bytes of staging buffer one `width`x`height` I420 frame takes: three planes,
/// each starting at a multiple of 512 bytes (Direct3D 12's placement alignment).
fn staged_size(width: u32, height: u32) -> u64 {
    let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
    let plane = |w: u32, h: u32| (u64::from(padded_row(w)) * u64::from(h)).next_multiple_of(STAGING_ALIGN);
    plane(width, height) + 2 * plane(cw, ch)
}

/// The shader's `Params` for the image drawn in `vp` (its texture coordinates
/// `uv0`..`uv1`), `taps` samples per side, with the remote pointer if any.
fn params_bytes(
    vp: Viewport,
    uv0: [f32; 2],
    uv1: [f32; 2],
    taps: u32,
    nv12: bool,
    cursor: Option<&CursorOverlay>,
) -> [u8; PARAMS_SIZE as usize] {
    let pixel = [(uv1[0] - uv0[0]) / vp.width, (uv1[1] - uv0[1]) / vp.height];
    let (on, c) = match cursor {
        Some(c) => (1u32, {
            let [x, y, w, h] = c.rect;
            let side = CURSOR_TEXTURE as f32;
            [x, y, x + w, y + h, c.shape.width as f32 / side, c.shape.height as f32 / side]
        }),
        None => (0, [0.0, 0.0, 1.0, 1.0, 1.0, 1.0]),
    };
    let words = [uv0[0], uv0[1], uv1[0], uv1[1], pixel[0], pixel[1]]
        .map(f32::to_bits)
        .into_iter()
        .chain([taps, u32::from(nv12)])
        .chain(c.map(f32::to_bits))
        .chain([on, 0]);
    let mut data = [0u8; PARAMS_SIZE as usize];
    for (to, word) in data.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        to.copy_from_slice(&word.to_le_bytes());
    }
    data
}

/// Alignment of each plane in the staging buffers.
const STAGING_ALIGN: u64 = 512;

/// Copies a `width`x`height` plane (`width` bytes per row) with rows `stride`
/// bytes apart: `write(offset, row)` for each row.
fn copy_rows(src: &[u8], width: usize, height: usize, stride: usize, mut write: impl FnMut(usize, &[u8])) {
    for (i, row) in src.chunks_exact(width).take(height).enumerate() {
        write(i * stride, row);
    }
}

/// Staging buffers kept for whole frames (see [`FrameStaging`]).
const STAGING_BUFFERS: usize = 3;

/// Reused staging buffers, one whole frame each, at most [`STAGING_BUFFERS`].
/// `Queue::write_texture` creates and destroys a staging buffer at every call,
/// and on an Intel UHD (Direct3D 12) each costs the graphics driver memory it
/// never gives back: ~100-200 bytes per call, ~400 per 1080p frame, +65-75 MB
/// an hour at 60 frames a second. wgpu's `StagingBelt` reuses them too but
/// adds buffers whenever the GPU lags and never drops them (+3.3 MB each time
/// the NUC got busy).
struct FrameStaging {
    size: u64,
    /// Each buffer with whether it is mapped and free.
    slots: Vec<(wgpu::Buffer, Arc<std::sync::atomic::AtomicBool>)>,
}

impl FrameStaging {
    fn new(size: u64) -> Self {
        Self { size, slots: Vec::new() }
    }

    /// A mapped buffer for one frame: a free one, a new one while there are
    /// fewer than [`STAGING_BUFFERS`], else one freed within a second of
    /// waiting for the GPU. `None`: none came free.
    fn take(&mut self, device: &wgpu::Device) -> Option<(wgpu::Buffer, Arc<std::sync::atomic::AtomicBool>)> {
        use std::sync::atomic::Ordering;
        let free = |slots: &[(wgpu::Buffer, Arc<std::sync::atomic::AtomicBool>)]| {
            slots.iter().position(|(_, ready)| ready.load(Ordering::Acquire))
        };
        let mut found = free(&self.slots);
        if found.is_none() && self.slots.len() < STAGING_BUFFERS && self.size > 0 {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("frame staging"),
                size: self.size,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            });
            self.slots.push((buffer, Arc::new(std::sync::atomic::AtomicBool::new(true))));
            found = Some(self.slots.len() - 1);
        }
        if found.is_none() {
            let wait = wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(std::time::Duration::from_secs(1)),
            };
            if let Err(e) = device.poll(wait) {
                tracing::debug!("no staging buffer free: {e}");
            }
            found = free(&self.slots);
        }
        let (buffer, ready) = self.slots[found?].clone();
        ready.store(false, Ordering::Release);
        Some((buffer, ready))
    }
}

struct Planes {
    width: u32,
    height: u32,
    y: wgpu::Texture,
    u: wgpu::Texture,
    v: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    /// The planes are a decoder's NV12 surface (the chroma interleaved in `u`),
    /// kept alive while drawn.
    nv12: bool,
    #[cfg(target_os = "macos")]
    _surface: Option<std::sync::Arc<nuvira_codec::DecodedSurface>>,
    /// Held while drawn: the decoder writes another one meanwhile.
    #[cfg(windows)]
    _shared: Option<std::sync::Arc<nuvira_codec::SharedSurface>>,
}

pub struct GpuRenderer {
    /// The card gave an error that drawing again does not cure, or is gone.
    lost: Arc<AtomicBool>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// `Params` of the shader.
    params: wgpu::Buffer,
    /// What `params` holds: rewritten only when it changes, through small
    /// reused staging buffers (`Queue::write_buffer` would make one each time,
    /// see [`FrameStaging`]).
    params_data: Option<[u8; PARAMS_SIZE as usize]>,
    params_belt: wgpu::util::StagingBelt,
    /// The planes' staging buffers.
    staging: FrameStaging,
    /// The remote pointer: its texture, the serial uploaded, where it goes.
    cursor_texture: wgpu::Texture,
    cursor_serial: Option<u32>,
    cursor: Option<CursorOverlay>,
    planes: Option<Planes>,
    view: View,
    pub adapter_info: String,
    pub backend: wgpu::Backend,
    /// Direct3D 12 with NV12 textures: the adapter's LUID, to open the decoder's
    /// shared textures (Windows).
    #[cfg(windows)]
    shared_luid: Option<(u32, i32)>,
    /// The decoder's shared textures opened here, by their id, with their
    /// bind group (made once, not at every frame).
    #[cfg(windows)]
    opened: std::collections::HashMap<u64, (wgpu::Texture, wgpu::BindGroup)>,
}

impl GpuRenderer {
    pub fn new(window: Arc<Window>) -> Result<Self> {
        let size = window.inner_size();
        let from_env = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        let attempts = if std::env::var_os("WGPU_BACKEND").is_some() {
            &[from_env.backends][..]
        } else {
            native_backends(gpu_forced())
        };
        let mut found = None;
        for &backends in attempts {
            // OpenGL (EGL) presents only on the window system's display: without its
            // handle EGL goes surfaceless and finds no adapter for the window.
            let mut desc =
                wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone()));
            desc.backends = backends;
            let instance = wgpu::Instance::new(desc);
            let surface = match instance.create_surface(window.clone()) {
                Ok(surface) => surface,
                Err(e) => {
                    tracing::debug!(?backends, "no surface: {e}");
                    continue;
                }
            };
            match pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            })) {
                // Windows' software rasterizer (WARP) answers for DX12 on cards whose driver
                // lacks it: ~670 ms per 1080p frame on an Intel HD Graphics, against ~6 ms for
                // the CPU renderer that `Renderer::new` falls back to.
                Ok(adapter)
                    if adapter.get_info().device_type == wgpu::DeviceType::Cpu
                        && std::env::var_os("WGPU_BACKEND").is_none() =>
                {
                    tracing::debug!(?backends, "only a software adapter: {}", adapter.get_info().name);
                }
                Ok(adapter) => {
                    found = Some((instance, surface, adapter));
                    break;
                }
                Err(e) => tracing::debug!(?backends, "no graphics card: {e}"),
            }
        }
        let (_instance, surface, adapter) = found.context("no compatible graphics card")?;
        let info = adapter.get_info();
        let adapter_info = format!("{} ({:?})", info.name, info.backend);
        let backend = info.backend;
        // Metal draws VideoToolbox's pictures as they are: the decoder keeps them
        // on the GPU.
        #[cfg(target_os = "macos")]
        nuvira_codec::set_native_frames(backend == wgpu::Backend::Metal);
        // Only the minimum limits (WebGL2's) plus the card's maximum resolution are requested:
        // the viewer uses no compute shaders, and cards reached through OpenGL do not offer them.
        let required_limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
        // Windows: NV12 textures, to draw Media Foundation's pictures as they are.
        #[cfg(windows)]
        let shared_luid = (backend == wgpu::Backend::Dx12
            && adapter.features().contains(wgpu::Features::TEXTURE_FORMAT_NV12))
        .then(|| adapter_luid(&adapter))
        .flatten();
        #[cfg(windows)]
        let required_features =
            if shared_luid.is_some() { wgpu::Features::TEXTURE_FORMAT_NV12 } else { wgpu::Features::empty() };
        #[cfg(not(windows))]
        let required_features = wgpu::Features::empty();
        #[cfg(windows)]
        nuvira_codec::set_native_frames(shared_luid.is_some());
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_limits,
            required_features,
            ..Default::default()
        }))
        .with_context(|| format!("wgpu device on {adapter_info}"))?;
        // Without these wgpu ends the program at the first error.
        let lost = Arc::new(AtomicBool::new(false));
        let flag = lost.clone();
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
            if !flag.swap(true, Ordering::AcqRel) {
                tracing::warn!("graphics error: {e}");
            }
        }));
        let flag = lost.clone();
        device.set_device_lost_callback(move |reason, message| {
            // Also called when the renderer is dropped.
            if reason != wgpu::DeviceLostReason::Destroyed && !flag.swap(true, Ordering::AcqRel) {
                tracing::warn!("graphics card lost: {message}");
            }
        });

        let caps = surface.get_capabilities(&adapter);
        // The shader produces values already in sRGB gamma: a non-sRGB format is needed,
        // otherwise the GPU would convert them a second time (washed-out image).
        let format = caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(caps.formats[0]);
        // Mailbox: no tearing and no queue of old frames. Without Mailbox (e.g. OpenGL)
        // Immediate: some tearing, but Fifo would wait for vsync before and after every frame
        // (measured ~40 ms per frame on an Intel HD 2500).
        let present_mode = [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate]
            .into_iter()
            .find(|m| caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
        tracing::debug!(?present_mode, available = ?caps.present_modes, "presentation");
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("surface configuration")?;
        config.format = format;
        config.present_mode = present_mode;
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let tex_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                tex_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                tex_entry(5),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("params"),
            size: PARAMS_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let cursor_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cursor"),
            size: wgpu::Extent3d { width: CURSOR_TEXTURE, height: CURSOR_TEXTURE, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        let params_belt = wgpu::util::StagingBelt::new(device.clone(), STAGING_CHUNK);
        Ok(Self {
            lost,
            surface,
            device,
            queue,
            config,
            pipeline,
            layout,
            sampler,
            params,
            params_data: None,
            params_belt,
            staging: FrameStaging::new(0),
            cursor_texture,
            cursor_serial: None,
            cursor: None,
            planes: None,
            view: View::default(),
            adapter_info,
            backend,
            #[cfg(windows)]
            shared_luid,
            #[cfg(windows)]
            opened: std::collections::HashMap::new(),
        })
    }

    /// Whether it must be made again (see [`Renderer::recover`]). Direct3D is asked:
    /// wgpu notices only at the next call that fails, and may panic there.
    pub fn lost(&self) -> bool {
        #[cfg(windows)]
        // SAFETY: a plain query of the renderer's own device.
        unsafe {
            if let Some(hal) = self.device.as_hal::<wgpu::hal::api::Dx12>()
                && let Err(e) = hal.raw_device().GetDeviceRemovedReason()
                && !self.lost.swap(true, Ordering::AcqRel)
            {
                tracing::warn!("graphics card lost: {e}");
            }
        }
        self.lost.load(Ordering::Acquire)
    }

    /// Uses the card unless it is gone.
    fn guard(&mut self, f: impl FnOnce(&mut Self)) {
        if !self.lost() {
            let lost = self.lost.clone();
            guarded(Some(&lost), || f(self));
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    fn create_planes(&self, width: u32, height: u32) -> Planes {
        let plane = |label, w, h| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let (y, u, v) = (plane("y", width, height), plane("u", cw, ch), plane("v", cw, ch));
        self.planes_of(width, height, y, u, v, false)
    }

    /// The bind group of these plane textures.
    fn planes_of(
        &self,
        width: u32,
        height: u32,
        y: wgpu::Texture,
        u: wgpu::Texture,
        v: wgpu::Texture,
        nv12: bool,
    ) -> Planes {
        let view = |t: &wgpu::Texture, plane: u32| {
            if t.format() == wgpu::TextureFormat::NV12 {
                // One NV12 texture: its luma and its interleaved chroma.
                let (aspect, format) = if plane == 0 {
                    (wgpu::TextureAspect::Plane0, wgpu::TextureFormat::R8Unorm)
                } else {
                    (wgpu::TextureAspect::Plane1, wgpu::TextureFormat::Rg8Unorm)
                };
                t.create_view(&wgpu::TextureViewDescriptor {
                    aspect,
                    format: Some(format),
                    ..Default::default()
                })
            } else {
                t.create_view(&Default::default())
            }
        };
        let (vy, vu, vv) = (view(&y, 0), view(&u, 1), view(&v, 2));
        let vc = view(&self.cursor_texture, 0);
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&vy) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&vu) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&vv) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 4, resource: self.params.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&vc) },
            ],
        });
        Planes {
            width,
            height,
            y,
            u,
            v,
            bind_group,
            nv12,
            #[cfg(target_os = "macos")]
            _surface: None,
            #[cfg(windows)]
            _shared: None,
        }
    }

    /// Windows with Direct3D 12: the decoder's shared NV12 texture drawn as it
    /// is (opened once, known by its id). False when it cannot be (another adapter
    /// or backend).
    #[cfg(windows)]
    fn upload_shared(&mut self, shared: &std::sync::Arc<nuvira_codec::SharedSurface>) -> bool {
        if self.shared_luid != Some(shared.luid) {
            return false;
        }
        // Not the handle's value: Windows gives it again once a texture is gone (another size).
        let key = shared.id;
        if !self.opened.contains_key(&key) {
            // SAFETY: the renderer's Direct3D 12 device; the handle is the decoder's
            // shared texture (NV12, of this size), alive while `shared` is.
            let texture = unsafe {
                let Some(hal) = self.device.as_hal::<wgpu::hal::api::Dx12>() else { return false };
                let mut resource: Option<windows::Win32::Graphics::Direct3D12::ID3D12Resource> = None;
                if let Err(e) = hal.raw_device().OpenSharedHandle(shared.handle(), &mut resource) {
                    tracing::debug!("shared texture not opened: {e}");
                    return false;
                }
                let Some(resource) = resource else { return false };
                let size =
                    wgpu::Extent3d { width: shared.width, height: shared.height, depth_or_array_layers: 1 };
                let texture = wgpu::hal::dx12::Device::texture_from_raw(
                    resource,
                    wgpu::TextureFormat::NV12,
                    wgpu::TextureDimension::D2,
                    size,
                    1,
                    1,
                );
                self.device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                    texture,
                    &wgpu::TextureDescriptor {
                        label: Some("decoded picture"),
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::NV12,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                    wgpu::TextureUses::RESOURCE,
                )
            };
            // A few textures rotate; another size: the old ones are gone.
            if self.opened.len() > 8 {
                self.opened.clear();
            }
            let planes = self.planes_of(
                shared.width,
                shared.height,
                texture.clone(),
                texture.clone(),
                texture.clone(),
                true,
            );
            self.opened.insert(key, (texture, planes.bind_group));
        }
        let (texture, bind_group) = self.opened[&key].clone();
        self.planes = Some(Planes {
            width: shared.width,
            height: shared.height,
            y: texture.clone(),
            u: texture.clone(),
            v: texture,
            bind_group,
            nv12: true,
            _shared: Some(shared.clone()),
        });
        true
    }

    /// macOS with Metal: the decoder's IOSurface drawn as it is, its two planes
    /// (Y, then the interleaved chroma) wrapped as textures with no copy. False
    /// when it cannot be done (another backend).
    #[cfg(target_os = "macos")]
    fn upload_surface(
        &mut self,
        width: u32,
        height: u32,
        surface: &std::sync::Arc<nuvira_codec::DecodedSurface>,
    ) -> bool {
        use objc2_metal::{MTLDevice, MTLPixelFormat, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage};
        if self.backend != wgpu::Backend::Metal {
            return false;
        }
        let io = surface.io_surface();
        if io.is_null() {
            return false;
        }
        // SAFETY: a valid IOSurface, kept alive by `surface` (stored in the planes).
        let io: &objc2_io_surface::IOSurfaceRef = unsafe { &*io.cast() };
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let make = |plane: usize, w: u32, h: u32, mtl: MTLPixelFormat, format: wgpu::TextureFormat| {
            // SAFETY: the Metal device of this renderer; the texture uses the
            // IOSurface's plane as its storage and is only read.
            unsafe {
                let hal = self.device.as_hal::<wgpu::hal::api::Metal>()?;
                let desc = MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    mtl, w as usize, h as usize, false,
                );
                desc.setUsage(MTLTextureUsage::ShaderRead);
                let raw = hal.raw_device().newTextureWithDescriptor_iosurface_plane(&desc, io, plane)?;
                let texture = wgpu::hal::metal::Device::texture_from_raw(
                    raw,
                    format,
                    MTLTextureType::Type2D,
                    1,
                    1,
                    wgpu::hal::CopyExtent { width: w, height: h, depth: 1 },
                    None,
                );
                Some(self.device.create_texture_from_hal::<wgpu::hal::api::Metal>(
                    texture,
                    &wgpu::TextureDescriptor {
                        label: Some("decoded plane"),
                        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                    // Written by the decoder, read by the shader only.
                    wgpu::TextureUses::RESOURCE,
                ))
            }
        };
        let Some(y) = make(0, width, height, MTLPixelFormat::R8Unorm, wgpu::TextureFormat::R8Unorm) else {
            return false;
        };
        let Some(uv) = make(1, cw, ch, MTLPixelFormat::RG8Unorm, wgpu::TextureFormat::Rg8Unorm) else {
            return false;
        };
        let v = make(1, cw, ch, MTLPixelFormat::RG8Unorm, wgpu::TextureFormat::Rg8Unorm)
            .unwrap_or_else(|| uv.clone());
        let mut planes = self.planes_of(width, height, y, uv, v, true);
        planes._surface = Some(surface.clone());
        self.planes = Some(planes);
        true
    }

    /// Uploads a decoded frame to the GPU.
    pub fn upload(&mut self, frame: &YuvFrame) {
        let _t = TraceTime("upload", std::time::Instant::now());
        #[cfg(windows)]
        if let Some(shared) = &frame.shared {
            if self.upload_shared(shared) {
                return;
            }
            let planes = frame.with_planes();
            if !planes.y.is_empty() {
                return self.upload(&planes);
            }
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(surface) = &frame.surface {
            if self.upload_surface(frame.width, frame.height, surface) {
                return;
            }
            // Not drawable as it is: its planes read into RAM.
            let planes = frame.with_planes();
            if !planes.y.is_empty() {
                return self.upload(&planes);
            }
            return;
        }
        let fits = self
            .planes
            .as_ref()
            .is_some_and(|p| p.width == frame.width && p.height == frame.height && !p.nv12);
        if !fits {
            self.planes = Some(self.create_planes(frame.width, frame.height));
            // Staging buffers of the new size: those of the old one are dropped
            // (once the GPU is done with them).
            self.staging = FrameStaging::new(staged_size(frame.width, frame.height));
        }
        let planes = self.planes.as_ref().expect("planes created");
        let (cw, ch) = (frame.width.div_ceil(2), frame.height.div_ceil(2));
        let list = [
            (&planes.y, &frame.y, frame.width, frame.height),
            (&planes.u, &frame.u, cw, ch),
            (&planes.v, &frame.v, cw, ch),
        ];
        if let Some((w, h, len)) =
            list.iter().find_map(|&(_, d, w, h)| (d.len() < (w * h) as usize).then_some((w, h, d.len())))
        {
            tracing::debug!(len, w, h, "plane shorter than its size: frame not drawn");
            return;
        }
        let staged = self.staging.take(&self.device).and_then(|(buffer, ready)| {
            let mut copies = Vec::with_capacity(list.len());
            {
                let mut view = buffer.slice(..).get_mapped_range_mut().ok()?;
                let mut offset = 0u64;
                for &(texture, data, w, h) in &list {
                    let stride = padded_row(w);
                    let base = offset as usize;
                    copy_rows(data, w as usize, h as usize, stride as usize, |at, row| {
                        view.slice(base + at..base + at + row.len()).copy_from_slice(row)
                    });
                    copies.push((texture, offset, stride, w, h));
                    offset = (offset + u64::from(stride) * u64::from(h)).next_multiple_of(STAGING_ALIGN);
                }
            }
            buffer.unmap();
            Some((buffer, ready, copies))
        });
        let Some((buffer, ready, copies)) = staged else {
            // No staging buffer came free (the GPU is stuck): the frame goes the
            // way that costs driver memory rather than being lost.
            for (texture, data, w, h) in list {
                self.queue.write_texture(
                    texture.as_image_copy(),
                    data,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(w),
                        rows_per_image: Some(h),
                    },
                    wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                );
            }
            return;
        };
        let mut encoder =
            self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("upload") });
        for (texture, offset, stride, w, h) in copies {
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset,
                        bytes_per_row: Some(stride),
                        rows_per_image: Some(h),
                    },
                },
                texture.as_image_copy(),
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        }
        // Mapped again for the next frame once the GPU has copied it.
        encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Write, .., move |result| {
            if result.is_ok() {
                ready.store(true, std::sync::atomic::Ordering::Release);
            }
        });
        self.queue.submit([encoder.finish()]);
    }

    /// Where the image ends up in the window.
    pub fn viewport(&self) -> Viewport {
        let Some(p) = &self.planes else { return Viewport::default() };
        place(p.width, p.height, self.config.width, self.config.height, self.view)
    }

    pub fn set_view(&mut self, view: View) {
        self.view = view;
    }

    /// The remote pointer drawn on the image (`None`: not drawn). Whether the
    /// picture changes.
    pub fn set_cursor(&mut self, cursor: Option<CursorOverlay>) -> bool {
        let same = match (&self.cursor, &cursor) {
            (None, None) => true,
            (Some(a), Some(b)) => a.shape.serial == b.shape.serial && a.rect == b.rect,
            _ => false,
        };
        if let Some(c) = &cursor
            && self.cursor_serial != Some(c.shape.serial)
        {
            let s = &c.shape;
            self.queue.write_texture(
                self.cursor_texture.as_image_copy(),
                &s.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(s.width * 4),
                    rows_per_image: Some(s.height),
                },
                wgpu::Extent3d { width: s.width, height: s.height, depth_or_array_layers: 1 },
            );
            self.cursor_serial = Some(s.serial);
        }
        self.cursor = cursor;
        !same
    }

    pub fn render(&mut self) {
        let t = std::time::Instant::now();
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            _ => return,
        };
        let view = frame.texture.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        // Where the image goes and the shader's parameters, written to the GPU
        // only when they change (they seldom do: window, view or remote pointer).
        let draw = self.planes.as_ref().and_then(|planes| {
            let (vp, uv0, uv1) = self.viewport().visible(self.config.width, self.config.height)?;
            let n = taps(planes.width, self.viewport().width);
            Some((vp, params_bytes(vp, uv0, uv1, n, planes.nv12, self.cursor.as_ref())))
        });
        if let Some((_, data)) = &draw
            && self.params_data.as_ref() != Some(data)
        {
            let size = wgpu::BufferSize::new(PARAMS_SIZE).expect("non-zero");
            self.params_belt.write_buffer(&mut encoder, &self.params, 0, size).copy_from_slice(data);
            self.params_data = Some(*data);
        }
        self.params_belt.finish_and_recall_on_submit(&encoder);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if let Some(planes) = &self.planes
                && let Some((vp, _)) = draw
            {
                pass.set_viewport(vp.x, vp.y, vp.width, vp.height, 0.0, 1.0);
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &planes.bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        self.queue.submit([encoder.finish()]);
        let t_present = std::time::Instant::now();
        self.queue.present(frame);
        tracing::trace!(acquire_submit = ?(t_present - t), present = ?t_present.elapsed(), "render");
    }
}

/// A card lost again this soon is given up: the CPU draws until the window closes.
const AGAIN: Duration = Duration::from_secs(60);
/// While no card can be opened (the driver is starting again), it is tried this
/// often, for this long; then the CPU draws.
const RETRY: Duration = Duration::from_secs(1);
const GIVE_UP: Duration = Duration::from_secs(10);

/// What to do after the graphics card was lost: when to open it again, when to go
/// on with the CPU.
#[derive(Debug, Default)]
struct Losses {
    /// The last time it was lost.
    last: Option<Instant>,
    /// Nothing draws: since when, and when to try again.
    missing: Option<(Instant, Instant)>,
    cpu: bool,
}

impl Losses {
    fn lost(&mut self, now: Instant) {
        self.cpu |= self.last.replace(now).is_some_and(|last| now.duration_since(last) < AGAIN);
        self.missing = Some((now, now));
    }

    fn due(&self, now: Instant) -> bool {
        self.missing.is_some_and(|(_, next)| now >= next)
    }

    /// Nothing could be opened.
    fn failed(&mut self, now: Instant) {
        let since = self.missing.map_or(now, |(since, _)| since);
        self.cpu |= now.duration_since(since) >= GIVE_UP;
        self.missing = Some((since, now + RETRY));
    }
}

enum Draw {
    Gpu(Box<GpuRenderer>),
    Cpu(Box<crate::cpu::CpuRenderer>),
    /// The graphics card was lost and nothing is open in its place yet.
    Nothing,
}

/// The drawing method chosen for this window, and what it needs to change it.
pub struct Renderer {
    draw: Draw,
    window: Arc<Window>,
    view: View,
    cursor: Option<CursorOverlay>,
    /// Where the picture was, while nothing draws.
    viewport: Viewport,
    losses: Losses,
}

impl Renderer {
    /// GPU (wgpu) if there is a modern API; CPU if the card is reachable only through OpenGL or wgpu fails.
    /// `NUVIRA_RENDERER=gpu|cpu` forces the choice.
    pub fn new(window: Arc<Window>) -> Result<(Self, String)> {
        let (draw, info) = Self::open(&window)?;
        let renderer = Self {
            draw,
            window,
            view: View::default(),
            cursor: None,
            viewport: Viewport::default(),
            losses: Losses::default(),
        };
        Ok((renderer, info))
    }

    fn open(window: &Arc<Window>) -> Result<(Draw, String)> {
        let forced = std::env::var("NUVIRA_RENDERER").ok();
        if forced.as_deref() != Some("cpu") {
            match GpuRenderer::new(window.clone()) {
                Ok(gpu) if gpu.backend != wgpu::Backend::Gl || forced.as_deref() == Some("gpu") => {
                    let info = gpu.adapter_info.clone();
                    return Ok((Draw::Gpu(Box::new(gpu)), info));
                }
                Ok(gpu) => {
                    tracing::info!("{} available only through OpenGL: drawing with the CPU", gpu.adapter_info)
                }
                Err(e) if forced.as_deref() == Some("gpu") => return Err(e),
                Err(e) => tracing::info!("wgpu not available ({e:#}): drawing with the CPU"),
            }
        }
        let cpu = crate::cpu::CpuRenderer::new(window.clone())?;
        Ok((Draw::Cpu(Box::new(cpu)), CPU_INFO.into()))
    }

    /// Once the graphics card was lost (its driver restarted, was updated, crashed),
    /// opens it again, or goes on with the CPU: to be called after drawing. The new
    /// renderer's description when there is one, which has no picture yet.
    /// `NUVIRA_RENDERER=gpu` never goes over to the CPU.
    pub fn recover(&mut self) -> Option<String> {
        let now = Instant::now();
        if matches!(&self.draw, Draw::Gpu(gpu) if gpu.lost()) {
            self.viewport = self.viewport();
            // Gone before another one takes the window.
            if let Draw::Gpu(gpu) = std::mem::replace(&mut self.draw, Draw::Nothing) {
                guarded(None, || drop(gpu));
            }
            self.losses.lost(now);
        }
        if !matches!(self.draw, Draw::Nothing) || !self.losses.due(now) {
            return None;
        }
        let forced = gpu_forced();
        let made = if self.losses.cpu && !forced {
            nuvira_codec::set_native_frames(false);
            crate::cpu::CpuRenderer::after_gpu(self.window.clone())
                .map(|cpu| (Draw::Cpu(Box::new(cpu)), CPU_INFO.to_string()))
        } else {
            guarded(None, || GpuRenderer::new(self.window.clone()))
                .unwrap_or_else(|| Err(anyhow::anyhow!("wgpu panicked")))
                .and_then(|gpu| {
                    anyhow::ensure!(!gpu.lost(), "lost again at once");
                    anyhow::ensure!(gpu.backend != wgpu::Backend::Gl || forced, "only through OpenGL");
                    let info = gpu.adapter_info.clone();
                    Ok((Draw::Gpu(Box::new(gpu)), info))
                })
        };
        match made {
            Ok((draw, info)) => {
                tracing::warn!("the graphics card was lost: drawing again with {info}");
                self.draw = draw;
                self.losses.missing = None;
                self.set_view(self.view);
                self.set_cursor(self.cursor.clone());
                Some(info)
            }
            Err(e) => {
                tracing::debug!("graphics card not open yet: {e:#}");
                self.losses.failed(now);
                // A still picture brings no event of its own to try again at.
                let window = self.window.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(RETRY);
                    window.request_redraw();
                });
                None
            }
        }
    }

    /// Tests: the graphics card is lost now, as when its driver restarts.
    #[cfg(windows)]
    #[allow(dead_code)]
    pub fn lose_card(&self) {
        use windows::Win32::Graphics::Direct3D12::ID3D12Device5;
        use windows::core::Interface;
        let Draw::Gpu(gpu) = &self.draw else { return };
        // SAFETY: the renderer's own Direct3D 12 device, removed on purpose.
        unsafe {
            if let Some(hal) = gpu.device.as_hal::<wgpu::hal::api::Dx12>()
                && let Ok(device) = hal.raw_device().cast::<ID3D12Device5>()
            {
                device.RemoveDevice();
            }
        }
    }

    pub fn upload(&mut self, frame: &YuvFrame) {
        match &mut self.draw {
            Draw::Gpu(r) => r.guard(|r| r.upload(frame)),
            Draw::Cpu(r) => r.upload(&frame.with_planes()),
            Draw::Nothing => {}
        }
    }

    pub fn render(&mut self) {
        match &mut self.draw {
            Draw::Gpu(r) => r.guard(|r| r.render()),
            Draw::Cpu(r) => {
                if let Err(e) = r.render() {
                    tracing::debug!("presentation failed: {e:#}");
                }
            }
            Draw::Nothing => {}
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        match &mut self.draw {
            Draw::Gpu(r) => r.guard(|r| r.resize(width, height)),
            Draw::Cpu(r) => r.resize(width, height),
            Draw::Nothing => {}
        }
    }

    pub fn viewport(&self) -> Viewport {
        match &self.draw {
            Draw::Gpu(r) => r.viewport(),
            Draw::Cpu(r) => r.viewport(),
            Draw::Nothing => self.viewport,
        }
    }

    pub fn set_view(&mut self, view: View) {
        self.view = view;
        match &mut self.draw {
            Draw::Gpu(r) => r.set_view(view),
            Draw::Cpu(r) => r.set_view(view),
            Draw::Nothing => {}
        }
    }

    /// The remote pointer drawn on the image; whether the picture changes.
    pub fn set_cursor(&mut self, cursor: Option<CursorOverlay>) -> bool {
        self.cursor.clone_from(&cursor);
        match &mut self.draw {
            Draw::Gpu(r) => {
                let mut changed = false;
                r.guard(|r| changed = r.set_cursor(cursor));
                changed
            }
            Draw::Cpu(r) => r.set_cursor(cursor),
            Draw::Nothing => false,
        }
    }
}

const CPU_INFO: &str = "CPU (softbuffer)";

/// Runs something that uses the graphics card: wgpu panics in a few calls when the
/// card is gone, and that must not end the session. `None` after a panic, noted in
/// `lost`.
fn guarded<T>(lost: Option<&AtomicBool>, f: impl FnOnce() -> T) -> Option<T> {
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok();
    if done.is_none()
        && let Some(lost) = lost
    {
        lost.store(true, Ordering::Release);
    }
    done
}

/// The LUID of a Direct3D 12 adapter of wgpu.
#[cfg(windows)]
fn adapter_luid(adapter: &wgpu::Adapter) -> Option<(u32, i32)> {
    // SAFETY: reading the description of the adapter wgpu made.
    unsafe {
        let hal = adapter.as_hal::<wgpu::hal::api::Dx12>()?;
        let desc = hal.raw_adapter().GetDesc1().ok()?;
        Some((desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lost once, the card is opened again; lost again within a minute, or not to be
    /// opened for 10 s, the CPU draws.
    #[test]
    fn the_cpu_draws_after_a_second_loss() {
        let start = Instant::now();
        let mut l = Losses::default();
        assert!(!l.due(start));
        l.lost(start);
        assert!(l.due(start) && !l.cpu);
        l.failed(start);
        assert!(!l.due(start + RETRY / 2) && l.due(start + RETRY) && !l.cpu);
        l.failed(start + GIVE_UP);
        assert!(l.cpu, "not to be opened");

        let mut l = Losses::default();
        l.lost(start);
        l.missing = None;
        l.lost(start + 2 * AGAIN);
        assert!(!l.cpu, "long after");
        l.lost(start + 2 * AGAIN + AGAIN / 2);
        assert!(l.cpu, "again");
    }

    /// A panic of wgpu ends that call, not the session.
    #[test]
    fn a_panic_counts_as_a_loss() {
        let lost = AtomicBool::new(false);
        assert_eq!(guarded(Some(&lost), || 5), Some(5));
        assert!(!lost.load(Ordering::Acquire));
        assert_eq!(guarded(Some(&lost), || -> u32 { panic!("Parent device is lost") }), None);
        assert!(lost.load(Ordering::Acquire));
    }

    #[test]
    fn real_size_follows_the_pan() {
        // 1280x1024 screen in a 1366x768 window (the test laptop).
        let at = |pan| place(1280, 1024, 1366, 768, View { actual: true, pan });
        let top = at((0.0, 0.0));
        assert_eq!((top.x, top.y, top.width, top.height), (43.0, 0.0, 1280.0, 1024.0));
        let bottom = at((1.0, 1.0));
        assert_eq!((bottom.x, bottom.y), (43.0, -256.0));
        // The mouse at the bottom of the window points at the bottom of the screen.
        assert_eq!(bottom.normalize(700.0, 768.0).map(|(_, y)| y), Some(1.0));
        let (vis, uv0, uv1) = bottom.visible(1366, 768).expect("visible");
        assert_eq!((vis.x, vis.y, vis.width, vis.height), (43.0, 0.0, 1280.0, 768.0));
        assert_eq!((uv0, uv1), ([0.0, 0.25], [1.0, 1.0]));
    }

    #[test]
    fn every_pixel_at_real_size_reaches_its_own() {
        // 1280x800 in a window of the same size: each pixel of the window is the
        // same pixel on the remote screen, as the agents compute it.
        let view = place(1280, 800, 1280, 800, View::default());
        for px in 0..1280 {
            let (x, y) = view.normalize(f64::from(px), f64::from(px % 800)).expect("inside");
            assert_eq!((x * 1279.0).round() as u32, px);
            assert_eq!((y * 799.0).round() as u32, px % 800);
        }
        assert_eq!(view.normalize(1279.0, 799.0), Some((1.0, 1.0)));
        assert_eq!(view.normalize(-1.0, 0.0), None);
        assert_eq!(view.normalize(1281.0, 0.0), None);
    }

    #[test]
    fn shrinking_averages_samples() {
        // Fitted: 1024 rows into 768, 75%: two samples per side.
        let fitted = place(1280, 1024, 1366, 768, View::default());
        assert_eq!(fitted.height, 768.0);
        assert_eq!(taps(1280, fitted.width), 2);
        assert_eq!(taps(1280, 1280.0), 1);
        assert_eq!(taps(3840, 640.0), 4);
    }

    #[test]
    fn planes_fit_the_staging_buffers_with_aligned_rows() {
        // 1920 is not a multiple of 256: rows padded to 2048, chroma 960 to 1024.
        assert_eq!(padded_row(1920), 2048);
        assert_eq!(padded_row(960), 1024);
        assert_eq!(padded_row(1024), 1024);
        assert_eq!(staged_size(1920, 1080), 2048 * 1080 + 2 * 1024 * 540);
        // Odd sizes: chroma rounded up, every plane starting at 512 bytes.
        let odd = staged_size(1366, 767);
        assert_eq!(odd, (1536 * 767u64).next_multiple_of(512) + 2 * (768 * 384u64).next_multiple_of(512));
        // A frame staged as `upload` does fits in one buffer of that size.
        let mut used = 0u64;
        for (w, h) in [(1366u32, 767u32), (683, 384), (683, 384)] {
            used = used.next_multiple_of(STAGING_ALIGN) + u64::from(padded_row(w)) * u64::from(h);
        }
        assert!(used <= odd);
    }

    #[test]
    fn rows_land_at_their_stride() {
        let (w, h, stride) = (3usize, 2usize, 8usize);
        let src = [1u8, 2, 3, 4, 5, 6];
        let mut dst = vec![0u8; stride * h];
        copy_rows(&src, w, h, stride, |at, row| dst[at..at + row.len()].copy_from_slice(row));
        assert_eq!(dst, [1, 2, 3, 0, 0, 0, 0, 0, 4, 5, 6, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn params_change_only_with_what_is_drawn() {
        let vp = Viewport { x: 0.0, y: 0.0, width: 960.0, height: 540.0 };
        let a = params_bytes(vp, [0.0, 0.0], [1.0, 1.0], 2, false, None);
        // The same picture: the same bytes, so the buffer is not written again.
        assert_eq!(a, params_bytes(vp, [0.0, 0.0], [1.0, 1.0], 2, false, None));
        let word = |d: &[u8; 64], i: usize| u32::from_le_bytes(d[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(f32::from_bits(word(&a, 2)), 1.0);
        assert_eq!(f32::from_bits(word(&a, 4)), 1.0 / 960.0);
        assert_eq!((word(&a, 6), word(&a, 7), word(&a, 14)), (2, 0, 0));
        let shape =
            CursorShape { serial: 1, width: 32, height: 16, hot_x: 0, hot_y: 0, rgba: Arc::new(Vec::new()) };
        let cursor = CursorOverlay { shape, rect: [0.25, 0.5, 0.01, 0.02] };
        let b = params_bytes(vp, [0.0, 0.0], [1.0, 1.0], 2, true, Some(&cursor));
        assert_ne!(a, b);
        assert_eq!((word(&b, 7), word(&b, 14)), (1, 1));
        assert_eq!(f32::from_bits(word(&b, 8)), 0.25);
        assert_eq!(f32::from_bits(word(&b, 12)), 32.0 / 256.0);
    }
}
