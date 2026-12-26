//! Images that stay on the GPU (Windows, Direct3D 11).
//!
//! DXGI capture produces BGRA textures; the card's video processor
//! (D3D11 Video Processor) converts them to NV12 and the hardware encoder reads
//! them directly, without going through RAM.

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

/// Direct3D 11 device shared between capture and encoder.
#[derive(Clone)]
pub struct GpuDevice(pub ID3D11Device);

/// BGRA texture of a captured frame.
#[derive(Clone)]
pub struct GpuTexture(pub ID3D11Texture2D);

// The device is free-threaded and the immediate context is protected (SetMultithreadProtected):
// references can move from one thread to another.
unsafe impl Send for GpuDevice {}
unsafe impl Sync for GpuDevice {}
unsafe impl Send for GpuTexture {}
unsafe impl Sync for GpuTexture {}

/// Rotating NV12 output textures: the encoder holds some until it is done.
const NV12_POOL: usize = 4;

/// Video processor colour space: bits 4-5 = nominal range (1 = 16-235),
/// bit 2 = matrix (0 = BT.601), bit 1 = RGB range (0 = full 0-255).
const COLOR_RGB_FULL: u32 = 0;
const COLOR_YUV_BT601_LIMITED: u32 = 1 << 4;

/// BGRA → NV12 conversion on the GPU, scaling to the output size when it is smaller.
pub struct Nv12Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    /// Input views for the capture textures (always the same ones, rotating).
    input_views: Vec<(usize, ID3D11VideoProcessorInputView)>,
}

impl Nv12Converter {
    /// Converter from `input` (BGRA) to `output` (NV12) sizes.
    pub fn new(device: &ID3D11Device, input: (u32, u32), output: (u32, u32)) -> Result<Self> {
        let ((in_w, in_h), (width, height)) = (input, output);
        let video_device: ID3D11VideoDevice =
            device.cast().context("the card does not offer the D3D11 video processor")?;
        let context = unsafe { device.GetImmediateContext() }?;
        let video_context: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }?;
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: COLOR_RGB_FULL },
            );
            video_context.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: COLOR_YUV_BT601_LIMITED },
            );
            // No automatic driver "enhancements": a faithful conversion is wanted.
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // The whole screen into the whole output (scaled when the sizes differ).
            let rect = |w: u32, h: u32| RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&rect(in_w, in_h)));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&rect(width, height)));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&rect(width, height)));
        }

        let mut outputs = Vec::with_capacity(NV12_POOL);
        for _ in 0..NV12_POOL {
            let texture = create_nv12(device, width, height)?;
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut view = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &texture,
                    &enumerator,
                    &view_desc,
                    Some(&mut view),
                )
            }?;
            outputs.push((texture, view.ok_or_else(|| anyhow!("missing output view"))?));
        }
        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            outputs,
            next: 0,
            input_views: Vec::new(),
        })
    }

    fn input_view(&mut self, texture: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        let key = texture.as_raw() as usize;
        if let Some((_, view)) = self.input_views.iter().find(|(k, _)| *k == key) {
            return Ok(view.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(texture, &self.enumerator, &desc, Some(&mut view))
        }?;
        let view = view.ok_or_else(|| anyhow!("missing input view"))?;
        // The capture textures are few; if they change (new resolution) it starts over.
        if self.input_views.len() >= 8 {
            self.input_views.clear();
        }
        self.input_views.push((key, view.clone()));
        Ok(view)
    }

    /// Converts `bgra` into the next free NV12 texture and returns it.
    pub fn convert(&mut self, bgra: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
        let input = self.input_view(bgra)?;
        let (texture, output) = self.outputs[self.next].clone();
        self.next = (self.next + 1) % self.outputs.len();
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let result = unsafe {
            self.video_context.VideoProcessorBlt(&self.processor, &output, 0, std::slice::from_ref(&stream))
        };
        // SAFETY: the reference to the view must be released only once.
        unsafe { std::mem::ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("VideoProcessorBlt")?;
        Ok(texture)
    }
}

fn create_nv12(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // Not every driver accepts the VIDEO_ENCODER flag: without it, the encoder copies internally.
    if unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.is_err() {
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.context("NV12 texture")?;
    }
    texture.ok_or_else(|| anyhow!("missing NV12 texture"))
}

/// D3D11 device on the default card, ready for the video processor and sharing between threads.
/// Used by the encoder test, when capture is not open yet.
pub fn create_device() -> Result<ID3D11Device> {
    let (mut device, mut context) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .context("D3D11CreateDevice")?;
    let context: ID3D11DeviceContext = context.ok_or_else(|| anyhow!("missing D3D11 context"))?;
    if let Ok(mt) = context.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    device.ok_or_else(|| anyhow!("missing D3D11 device"))
}

/// Reads BGRA textures back into RAM (packed rows, `width * 4` bytes) through a
/// staging texture kept between calls: for the software encoder when the hardware
/// one failed during a session whose capture stays on the GPU.
#[derive(Default)]
pub struct TextureReader {
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl TextureReader {
    /// Copies `texture` into `out` and returns its size.
    pub fn read(
        &mut self,
        device: &ID3D11Device,
        texture: &ID3D11Texture2D,
        out: &mut Vec<u8>,
    ) -> Result<(u32, u32)> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let (width, height) = (desc.Width, desc.Height);
        if !matches!(&self.staging, Some((_, w, h)) if (*w, *h) == (width, height)) {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
                .context("staging texture")?;
            self.staging = Some((staging.ok_or_else(|| anyhow!("missing staging texture"))?, width, height));
        }
        let (staging, _, _) = self.staging.as_ref().expect("staging texture");
        let context = unsafe { device.GetImmediateContext() }?;
        let row = width as usize * 4;
        out.clear();
        out.reserve(row * height as usize);
        unsafe {
            context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).context("Map")?;
            for y in 0..height as usize {
                let src = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
                out.extend_from_slice(std::slice::from_raw_parts(src, row));
            }
            context.Unmap(staging, 0);
        }
        Ok((width, height))
    }
}

/// BGRA texture with the given content (packed rows, `width * 4` bytes).
pub fn upload_bgra(device: &ID3D11Device, width: u32, height: u32, data: &[u8]) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init =
        D3D11_SUBRESOURCE_DATA { pSysMem: data.as_ptr().cast(), SysMemPitch: width * 4, SysMemSlicePitch: 0 };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut texture)) }?;
    texture.ok_or_else(|| anyhow!("missing BGRA texture"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test that needs Direct3D 11 ends here on a computer without it; with
    /// `NUVIRA_EXPECT_D3D11=1` (a computer that has it) that is a failure.
    fn skip(why: &str) {
        let expected = std::env::var("NUVIRA_EXPECT_D3D11").is_ok_and(|v| v == "1");
        assert!(!expected, "NUVIRA_EXPECT_D3D11=1 but {why}");
        eprintln!("{why}: skipped");
    }

    /// What goes up comes back the same (the software fallback of Media Foundation
    /// reads the captured textures this way).
    #[test]
    fn texture_read_back() {
        let Ok(device) = create_device() else {
            skip("no D3D11 device");
            return;
        };
        let (w, h) = (322u32, 180u32);
        let data: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
        let texture = upload_bgra(&device, w, h, &data).unwrap();
        let mut reader = TextureReader::default();
        let mut out = Vec::new();
        assert_eq!(reader.read(&device, &texture, &mut out).unwrap(), (w, h));
        assert_eq!(out, data);
        // Again with the staging texture kept, then another size.
        assert_eq!(reader.read(&device, &texture, &mut out).unwrap(), (w, h));
        assert_eq!(out, data);
        let small = upload_bgra(&device, 64, 64, &data[..64 * 64 * 4]).unwrap();
        assert_eq!(reader.read(&device, &small, &mut out).unwrap(), (64, 64));
        assert_eq!(out, &data[..64 * 64 * 4]);
    }
}
