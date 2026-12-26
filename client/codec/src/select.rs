//! Automatic encoder choice.
//!
//! The hardware encoder is not always the fastest: on an i7-10710U with Intel UHD,
//! OpenH264 with NASM encodes 1080p in ~9 ms against ~11 for Quick Sync, and the
//! graphics card may be busy with something else. At start-up software, hardware
//! with the image from RAM and hardware with the image already on the GPU are
//! tried on a desktop-like image; the fastest is chosen and the decision holds
//! for the whole life of the process. On macOS VideoToolbox is taken whenever it
//! works: sessions hand it the capture's buffers with no copy (see `auto_plan`).

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tracing::info;

use crate::{BgraImage, EncoderPlan, EncoderSettings, VideoEncoder};

/// Test frames per encoder; the first `WARMUP` do not count (start-up, first keyframe).
const FRAMES: usize = 24;
const WARMUP: usize = 4;
/// Frame arrival rate during the test, like a 60 fps capture.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Hardware is preferred unless software is faster by more than this factor:
/// with equal times it leaves the CPU free.
const SOFTWARE_MARGIN: f64 = 1.25;

fn test_frames(w: usize, h: usize) -> [Vec<u8>; 2] {
    let frame = |shift: usize| {
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let p = &mut data[(y * w + x) * 4..][..4];
                // Background, window with rows of "text" moved by `shift` pixels.
                let in_window = (200 + shift..1000 + shift).contains(&x) && (150..750).contains(&y);
                let c = if in_window && (y / 18) % 2 == 0 && (x / 7) % 3 != 0 {
                    [20, 20, 20, 255]
                } else if in_window {
                    [250, 250, 250, 255]
                } else {
                    [((x + y) % 256) as u8, 120, 40, 255]
                };
                p.copy_from_slice(&c);
            }
        }
        data
    };
    [frame(0), frame(40)]
}

/// Average steady-state encoding time, in microseconds.
fn measure(encoder: &mut dyn VideoEncoder, frames: &[Vec<u8>; 2], w: u32, h: u32) -> anyhow::Result<f64> {
    measure_with(|i| {
        let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &frames[i % 2] };
        encoder.encode(&image, i == 0).map(drop)
    })
}

/// Like [`measure`], with the images uploaded to the GPU first.
#[cfg(windows)]
fn measure_gpu(settings: EncoderSettings, frames: &[Vec<u8>; 2], w: u32, h: u32) -> anyhow::Result<f64> {
    let device = crate::gpu::create_device()?;
    let textures = [
        crate::gpu::GpuTexture(crate::gpu::upload_bgra(&device, w, h, &frames[0])?),
        crate::gpu::GpuTexture(crate::gpu::upload_bgra(&device, w, h, &frames[1])?),
    ];
    let mut encoder =
        crate::create_encoder(EncoderPlan::HardwareGpu, settings, Some(crate::GpuDevice(device)))?;
    measure_with(|i| encoder.encode_texture(&textures[i % 2], (w, h), (w, h), i == 0).map(drop))
}

fn measure_with(mut encode: impl FnMut(usize) -> anyhow::Result<()>) -> anyhow::Result<f64> {
    let mut total = Duration::ZERO;
    for i in 0..FRAMES {
        let t = Instant::now();
        encode(i)?;
        let elapsed = t.elapsed();
        if i >= WARMUP {
            total += elapsed;
        }
        std::thread::sleep(FRAME_INTERVAL.saturating_sub(elapsed));
    }
    Ok(total.as_micros() as f64 / (FRAMES - WARMUP) as f64)
}

/// Creates `plan`'s encoder once and encodes one 1080p picture with it, the way a
/// session does (from a GPU texture with `HardwareGpu` on Windows): the first
/// encoder of a process takes the longest to start (Media Foundation and the
/// card's encoder loaded, 2-3.2 s on an Intel HD 630 at a sign-in), the next
/// ones less. The encoder is returned, to keep those loaded while it lives. On
/// Windows the session of the hardware encoder is kept apart instead, for the
/// first session's encoder to take over (`mf::park_warm`), until the returned
/// encoder is dropped. `device`: the D3D11 device the session's capture will
/// take too (Windows, `HardwareGpu`): the warm-up's whole session is then kept,
/// its device manager set already; without it the warm-up makes a device of its
/// own and leaves an MFT only activated. The agent's goes through
/// [`warm_up_with`].
#[cfg(all(test, windows))]
pub(crate) fn warm_up(
    plan: EncoderPlan,
    settings: EncoderSettings,
    device: Option<crate::GpuDevice>,
) -> anyhow::Result<crate::WarmEncoder> {
    warm_up_with(plan, settings, || device)
}

/// [`warm_up`], the device made by `make_device` (called only for
/// `HardwareGpu`) once a session's encoder already waits for the warm-up
/// (Windows, `mf::Parking`): making it is part of the warm-up.
pub(crate) fn warm_up_with(
    plan: EncoderPlan,
    settings: EncoderSettings,
    make_device: impl FnOnce() -> Option<crate::GpuDevice>,
) -> anyhow::Result<crate::WarmEncoder> {
    #[cfg(not(windows))]
    let _ = make_device;
    let (w, h) = (1920u32, 1080u32);
    let frame = vec![0x40u8; (w * h * 4) as usize];
    #[cfg(windows)]
    if matches!(plan, EncoderPlan::Hardware | EncoderPlan::HardwareGpu) {
        // From now until it is handed over, a session's encoder waits for it
        // (at most `mf::PARKING_WAIT`): also one that starts while this one
        // starts; such a session opened a second encoder from scratch next to
        // it, 1.1-1.7 s at the Lenovo's sign-in screen, 0.7 s before this one
        // was ready, and on PC-RTX failed once (2026-12-18). Also while the
        // device the session's capture takes is being made (~285 ms on PC-RTX).
        // Let go if the warm-up fails.
        let parking = crate::mf::Parking::start();
        let device = match plan {
            EncoderPlan::HardwareGpu => make_device(),
            _ => None,
        };
        let mut encoder = match plan {
            EncoderPlan::HardwareGpu => {
                let shared = device.is_some();
                let device = match device {
                    Some(device) => device.0,
                    None => crate::gpu::create_device()?,
                };
                let texture = crate::gpu::GpuTexture(crate::gpu::upload_bgra(&device, w, h, &frame)?);
                let mut encoder =
                    crate::MfEncoder::with_device(settings, crate::GpuDevice(device))?.for_warm_up();
                if shared {
                    encoder = encoder.on_shared_device();
                }
                encoder.encode_texture(&texture, (w, h), (w, h), true)?;
                encoder
            }
            _ => crate::MfEncoder::new(settings)?.for_warm_up(),
        };
        if plan == EncoderPlan::Hardware {
            let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &frame };
            encoder.encode(&image, true)?;
        }
        parking.handing_over();
        return Ok(crate::WarmEncoder { encoder: None, mf: Some(encoder), parking: Some(parking) });
    }
    let mut encoder = crate::create_encoder(plan, settings, None)?;
    let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &frame };
    encoder.encode(&image, true)?;
    Ok(crate::WarmEncoder {
        encoder: Some(encoder),
        #[cfg(windows)]
        mf: None,
        #[cfg(windows)]
        parking: None,
    })
}

/// Encoding plan in automatic mode (computed only once per process, with the
/// first session's settings).
pub(crate) fn auto_plan(settings: EncoderSettings) -> EncoderPlan {
    tested_plan(settings).0
}

/// [`auto_plan`], and whether its test is worth keeping ([`conclusive`]).
fn tested_plan(settings: EncoderSettings) -> (EncoderPlan, bool) {
    static PLAN: OnceLock<(EncoderPlan, bool)> = OnceLock::new();
    *PLAN.get_or_init(|| {
        let (w, h) = (1920u32, 1080u32);
        let frames = test_frames(w as usize, h as usize);
        let try_plan = |plan| {
            crate::create_encoder(plan, settings, None).and_then(|mut e| measure(e.as_mut(), &frames, w, h))
        };
        let software = try_plan(EncoderPlan::Software);
        let hardware = try_plan(EncoderPlan::Hardware);
        #[cfg(windows)]
        let hardware_gpu = measure_gpu(settings, &frames, w, h);
        #[cfg(not(windows))]
        let hardware_gpu: anyhow::Result<f64> = Err(anyhow::anyhow!("Windows only"));

        // Best hardware path, preferring the GPU with equal times.
        let best_hw = match (&hardware_gpu, &hardware) {
            (Ok(g), Ok(r)) if r < g => Some((EncoderPlan::Hardware, *r)),
            (Ok(g), _) => Some((EncoderPlan::HardwareGpu, *g)),
            (Err(_), Ok(r)) => Some((EncoderPlan::Hardware, *r)),
            (Err(_), Err(_)) => None,
        };
        let plan = match (best_hw, &software) {
            // macOS: the test gives VideoToolbox the picture from RAM, sessions give it
            // ScreenCaptureKit's buffers with no copy, and there it always did better.
            // Mac mini M1, 2026-12-03, a moving picture streamed at actual size: the
            // test said software 6.2 ms, hardware 9.4 ms (so OpenH264 was chosen), but
            // in 22 s sessions VideoToolbox took 4.7 s of agent CPU at 57 fps for
            // 1080p (OpenH264 15.2 s, 46 fps), 4.6 s at 29 fps for 4K (24.1 s, 17 fps)
            // and 5.6 s at 30 fps for 5K (54.9 s, 16 fps).
            (Some((plan, _)), _) if cfg!(target_os = "macos") => plan,
            (Some((_, hw)), Ok(sw)) if sw * SOFTWARE_MARGIN < hw => EncoderPlan::Software,
            (Some((plan, _)), _) => plan,
            (None, _) => EncoderPlan::Software,
        };
        let fmt = |r: &anyhow::Result<f64>| match r {
            Ok(us) => format!("{:.1} ms", us / 1000.0),
            Err(e) => format!("not available ({e:#})"),
        };
        info!(
            "1080p encoder test: software {}, hardware from RAM {}, hardware from GPU {} → {:?}",
            fmt(&software),
            fmt(&hardware),
            fmt(&hardware_gpu),
            plan
        );
        #[cfg(windows)]
        let installed = crate::mf::hardware_encoders().map_or(true, |list| !list.is_empty());
        #[cfg(not(windows))]
        let installed = true;
        (plan, conclusive(hardware.is_ok() && hardware_gpu.is_ok(), installed))
    })
}

/// Whether a test's result holds for the next processes too: not when a hardware
/// encoder that is `installed` returned an error (`worked` false). The card may have
/// been busy or its driver just starting, and the next processes would stay on the
/// second best for days.
fn conclusive(worked: bool, installed: bool) -> bool {
    worked || !installed
}

/// The automatic choice as kept in `file` by an earlier process of the same
/// program on the same graphics card and driver ([`test_key`]), for at most
/// [`KEPT_FOR`]: the agent of a Windows service starts again at every sign-in,
/// sign-out and user switch, and the test took ~3 s each time (5.6 s at boot)
/// before the agent registered. Without a key (other systems, no card) or an
/// entry that matches, the test runs as before and its result is kept, unless a
/// hardware encoder failed in it ([`conclusive`]).
pub(crate) fn kept_auto_plan(settings: EncoderSettings, file: &std::path::Path) -> EncoderPlan {
    let Some(key) = test_key(settings) else { return auto_plan(settings) };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    kept_plan(file, &key, now, || tested_plan(settings))
}

/// The plan kept in `file` for `key`, or that of `test`, kept if worth it.
fn kept_plan(
    file: &std::path::Path,
    key: &str,
    now: u64,
    test: impl FnOnce() -> (EncoderPlan, bool),
) -> EncoderPlan {
    if let Some(plan) = std::fs::read_to_string(file).ok().and_then(|text| read_kept(&text, key, now)) {
        info!("encoder as tested before on this graphics card and driver: {plan:?}");
        return plan;
    }
    let (plan, keep) = test();
    if !keep {
        info!("a hardware encoder failed in the test: its result is not kept");
    } else if let Err(e) = std::fs::write(file, format!("{key}\n{plan:?}\n{now}\n")) {
        tracing::warn!("encoder test result not kept: {e}");
    }
    plan
}

/// How long a kept test result is used (then the test runs again).
const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 3600);

/// The plan in a kept entry (`key`, plan, when, one per line), if it is for
/// `key` and not older than [`KEPT_FOR`] at `now` (seconds since 1970).
fn read_kept(text: &str, key: &str, now: u64) -> Option<EncoderPlan> {
    let mut lines = text.lines();
    if lines.next()? != key {
        return None;
    }
    let plan = match lines.next()? {
        "Software" => EncoderPlan::Software,
        "Hardware" => EncoderPlan::Hardware,
        "HardwareGpu" => EncoderPlan::HardwareGpu,
        _ => return None,
    };
    let when: u64 = lines.next()?.parse().ok()?;
    (when <= now && now - when < KEPT_FOR.as_secs()).then_some(plan)
}

/// What the test's result depends on: this program (version, size and time of
/// the executable), the settings, the graphics card the test uses (the
/// system's first) and its driver's version. `None` where they are not known.
fn test_key(settings: EncoderSettings) -> Option<String> {
    let exe = std::env::current_exe().ok()?.metadata().ok()?;
    let modified = exe.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let card = graphics_card()?;
    Some(format!(
        "v{} exe {} {modified} bps {} fps {} card {card}",
        env!("CARGO_PKG_VERSION"),
        exe.len(),
        settings.bitrate_bps,
        settings.max_fps
    ))
}

/// The first graphics card (the one `D3D11CreateDevice` takes) and its driver.
#[cfg(windows)]
fn graphics_card() -> Option<String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
    use windows::core::Interface;
    // SAFETY: plain DXGI queries on objects this function owns.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        let driver = adapter.CheckInterfaceSupport(&IDXGIDevice::IID).ok()?;
        let len = desc.Description.iter().position(|c| *c == 0).unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..len]);
        Some(format!(
            "{:04x}:{:04x}:{:08x}:{:x} driver {driver:x} {}",
            desc.VendorId,
            desc.DeviceId,
            desc.SubSysId,
            desc.Revision,
            name.trim()
        ))
    }
}

/// Elsewhere the result is not kept: the test runs in every process.
#[cfg(not(windows))]
fn graphics_card() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_result_only_for_the_same_key_and_not_too_old() {
        let text = "k1\nHardwareGpu\n1000\n";
        assert_eq!(read_kept(text, "k1", 1000), Some(EncoderPlan::HardwareGpu));
        assert_eq!(read_kept(text, "k1", 1000 + KEPT_FOR.as_secs() - 1), Some(EncoderPlan::HardwareGpu));
        assert_eq!(read_kept(text, "k1", 1000 + KEPT_FOR.as_secs()), None, "too old");
        assert_eq!(read_kept(text, "k1", 999), None, "from the future (clock changed)");
        assert_eq!(read_kept(text, "k2", 1000), None, "another card, driver or program");
        assert_eq!(read_kept("k1\nSoftware\n5\n", "k1", 6), Some(EncoderPlan::Software));
        assert_eq!(read_kept("k1\nHardware\n5\n", "k1", 6), Some(EncoderPlan::Hardware));
        assert_eq!(read_kept("k1\nOther\n5\n", "k1", 6), None);
        assert_eq!(read_kept("k1\nSoftware\n", "k1", 6), None);
        assert_eq!(read_kept("", "k1", 6), None);
    }

    /// A test in which a hardware encoder failed runs again in the next process.
    #[test]
    fn a_result_with_a_failed_encoder_is_not_kept() {
        let file = std::env::temp_dir().join(format!("nuvira-encoder-test-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let failed = || (EncoderPlan::Software, conclusive(false, true));
        assert_eq!(kept_plan(&file, "k", 1000, failed), EncoderPlan::Software);
        let worked = || (EncoderPlan::HardwareGpu, conclusive(true, true));
        assert_eq!(kept_plan(&file, "k", 1001, worked), EncoderPlan::HardwareGpu, "tested again");
        assert_eq!(kept_plan(&file, "k", 1002, || panic!("kept")), EncoderPlan::HardwareGpu);
        std::fs::remove_file(&file).unwrap();
        // No hardware encoder on this computer: nothing to try again.
        let none = || (EncoderPlan::Software, conclusive(false, false));
        assert_eq!(kept_plan(&file, "k", 1003, none), EncoderPlan::Software);
        assert_eq!(kept_plan(&file, "k", 1004, || panic!("kept")), EncoderPlan::Software);
        std::fs::remove_file(&file).unwrap();
    }

    /// On Windows the key names the card and its driver; it is the same twice.
    #[test]
    fn the_key_is_stable() {
        let settings = EncoderSettings::default();
        assert_eq!(test_key(settings), test_key(settings));
        if cfg!(windows) && graphics_card().is_some() {
            let key = test_key(settings).unwrap();
            assert!(key.contains("driver"), "{key}");
        }
    }
}
