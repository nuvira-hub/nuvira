//! Capture and encoding on two threads.
//!
//! The capture thread puts every new image in a slot; the encoding thread always
//! takes the most recent one. If encoding is slower than capture the intermediate
//! images are skipped: fps depend on the slower stage and not on the sum of the
//! two, and no delay builds up.
//!
//! When the viewer draws the image in a smaller area than the screen, the image is
//! encoded already reduced to that area (see [`encoded_size`]): on the GPU by the
//! colour conversion itself, on the CPU by averaging pixels.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use nuvira_capture::{Capturer, Display};
use nuvira_codec::{BgraImage, GpuDevice, SizeLimit, VideoEncoder};
use nuvira_proto::v1::VideoFrame;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Captured image waiting to be encoded.
struct Captured {
    width: u32,
    height: u32,
    stride: usize,
    data: Vec<u8>,
    captured_us: u64,
    /// GPU mode: the image is in this texture and `data` is empty.
    #[cfg(windows)]
    texture: Option<nuvira_codec::GpuTexture>,
    /// The image is in this DMA-BUF and `data` is empty (Linux, with a VA-API encoder that imports it).
    #[cfg(target_os = "linux")]
    dmabuf: Option<std::sync::Arc<nuvira_capture::dmabuf::DmaBuf>>,
    /// macOS: the image is in this ScreenCaptureKit buffer (GPU) and `data` is empty.
    #[cfg(target_os = "macos")]
    pixel_buffer: Option<std::sync::Arc<nuvira_capture::macos::PixelBuffer>>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Option<Captured>>,
    ready: Condvar,
    /// Already allocated buffers to reuse (avoids 8 MB of allocations per frame at 1080p).
    spare: Mutex<Vec<Vec<u8>>>,
    stop: AtomicBool,
    /// With `stop`: the encoding thread may be waiting for the session to take a frame.
    stopping: tokio::sync::Notify,
    /// Capture or encoder stopped in a way trying again does not cure
    /// ([`Pipeline::failed`]).
    failed: AtomicBool,
    /// The capture is the slower one, see `Capturer::second_best` ([`Pipeline::second_best`]).
    #[cfg(windows)]
    second_best: AtomicBool,
    captured: AtomicU64,
    skipped: AtomicU64,
    /// Size of the first and of the latest image captured ([`pack_view`] packing):
    /// they differ after the screen's resolution changed under the capture.
    first_size: AtomicU64,
    last_size: AtomicU64,
}

impl Shared {
    fn recycle(&self, buf: Vec<u8>) {
        let mut spare = self.spare.lock().expect("spare");
        if spare.len() < 3 {
            spare.push(buf);
        }
    }
}

/// Values the session changes while the pipeline runs.
#[derive(Clone)]
pub struct Controls {
    pub max_fps: Arc<AtomicU32>,
    /// Next frame must be a keyframe (set by the session, cleared when one is sent).
    pub keyframe: Arc<AtomicBool>,
    pub bitrate: Arc<AtomicU32>,
    /// Viewer's drawing area, see [`pack_view`].
    pub view: Arc<AtomicU64>,
    /// Statistics log (`NUVIRA_STATS`), only when it is on.
    pub stats: Option<Arc<crate::session_stats::AgentStats>>,
}

pub struct Pipeline {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Pipeline {
    /// Starts the two threads. Blocks until capture and encoder are ready.
    /// With `gpu` capture leaves the images on the graphics card and the encoder gets
    /// its device (if the source does not support it, images go through RAM).
    pub fn start(
        open_capturer: impl FnOnce() -> Result<Box<dyn Capturer>>,
        open_encoder: impl FnOnce(Option<GpuDevice>) -> Result<Box<dyn VideoEncoder>> + Send + 'static,
        gpu: bool,
        frames: mpsc::Sender<VideoFrame>,
        controls: Controls,
    ) -> Result<(Display, Self)> {
        let shared = Arc::new(Shared::default());
        let mut pipeline = Self { shared: shared.clone(), threads: Vec::new() };

        #[cfg_attr(not(any(windows, target_os = "macos")), allow(unused_mut))]
        let mut capturer = open_capturer()?;
        #[cfg(windows)]
        shared.second_best.store(capturer.second_best(), Ordering::Relaxed);
        #[cfg(windows)]
        let device = if gpu { capturer.enable_gpu_output().map(GpuDevice) } else { None };
        #[cfg(not(windows))]
        let device: Option<GpuDevice> = None;
        // macOS: the frames stay on the GPU; VideoToolbox takes them as they are,
        // another encoder gets them read into RAM.
        #[cfg(target_os = "macos")]
        capturer.enable_pixel_buffers();
        if gpu && device.is_none() {
            info!("the source does not offer images on the GPU: the encoder gets them from RAM");
        }
        let screen = capturer.display().clone();
        let stats = controls.stats.clone();

        // The encoder is created in the thread that will use it (Media Foundation initialises COM per thread).
        let (enc_ready_tx, enc_ready_rx) = std::sync::mpsc::channel();
        let s = shared.clone();
        pipeline.threads.push(std::thread::Builder::new().name("encoding".into()).spawn(move || {
            let encoder = match open_encoder(device) {
                Ok(e) => {
                    let _ = enc_ready_tx.send(Ok(e.name()));
                    e
                }
                Err(e) => {
                    let _ = enc_ready_tx.send(Err(e));
                    return;
                }
            };
            #[cfg(target_os = "macos")]
            precise_timers();
            encode_loop(&s, encoder, &frames, &controls);
        })?);

        let s = shared.clone();
        pipeline.threads.push(std::thread::Builder::new().name("capture".into()).spawn({
            let stats = stats.clone();
            move || capture_loop(&s, capturer, stats.as_deref())
        })?);

        // On error `pipeline` is dropped and stops the other thread.
        let encoder = enc_ready_rx.recv().map_err(|_| anyhow!("encoding thread ended"))??;
        if let Some(stats) = &stats {
            stats.started(encoder, screen.width, screen.height);
        }
        info!("streaming {} {}x{} with {encoder}", screen.name, screen.width, screen.height);
        Ok((screen, pipeline))
    }
}

impl Pipeline {
    /// The captured images' size when it is no longer the one this capture started
    /// with (the screen's resolution was changed at the computer, not by the session).
    pub fn size_changed(&self) -> Option<(u32, u32)> {
        size_changed(&self.shared)
    }

    /// The screen is captured with GDI because DXGI refused it (the display was off).
    #[cfg(windows)]
    pub fn second_best(&self) -> bool {
        self.shared.second_best.load(Ordering::Relaxed)
    }

    /// No picture comes from this pipeline any more, only opening it again can help:
    /// the graphics device is gone, the encoder stopped, a thread ended.
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Relaxed) || self.threads.iter().any(|t| t.is_finished())
    }
}

fn size_changed(shared: &Shared) -> Option<(u32, u32)> {
    let (first, last) = (shared.first_size.load(Ordering::Relaxed), shared.last_size.load(Ordering::Relaxed));
    (first != 0 && last != first).then_some(((last >> 32) as u32, last as u32))
}

/// Notes the size of a captured image (see [`Pipeline::size_changed`]).
fn note_size(shared: &Shared, width: u32, height: u32) {
    let size = pack_view(width, height);
    let _ = shared.first_size.compare_exchange(0, size, Ordering::Relaxed, Ordering::Relaxed);
    shared.last_size.store(size, Ordering::Relaxed);
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.ready.notify_all();
        // Kept for a thread not waiting yet. Without it a session dropped while its
        // capture was starting (ended at once at the PC) never ended: this waited for
        // the thread, the thread for a receiver dropped only after this.
        self.shared.stopping.notify_one();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn capture_loop(
    shared: &Shared,
    mut capturer: Box<dyn Capturer>,
    stats: Option<&crate::session_stats::AgentStats>,
) {
    let mut failing = false;
    let mut first = true;
    while !shared.stop.load(Ordering::Relaxed) {
        let frame = match capturer.next_frame(Duration::from_millis(100)) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(e) => {
                // E.g. secure desktop without nuvira-service: it is retried without closing
                // the session, reporting it only once.
                if !failing {
                    warn!("capture failed, retrying every half second: {e:#}");
                    failing = true;
                }
                if nuvira_capture::device_lost(&e) {
                    shared.failed.store(true, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        if std::mem::take(&mut failing) {
            info!("capture resumed");
        }
        if std::mem::take(&mut first) {
            tracing::debug!(width = frame.width, height = frame.height, "first image captured");
        }
        let mut data = shared.spare.lock().expect("spare").pop().unwrap_or_default();
        data.clear();
        data.extend_from_slice(&frame.data);
        let captured = Captured {
            width: frame.width,
            height: frame.height,
            stride: frame.stride,
            data,
            captured_us: frame.captured_us,
            #[cfg(windows)]
            texture: frame.texture.clone().map(nuvira_codec::GpuTexture),
            #[cfg(target_os = "linux")]
            dmabuf: frame.dmabuf.clone(),
            #[cfg(target_os = "macos")]
            pixel_buffer: frame.pixel_buffer.clone(),
        };
        shared.captured.fetch_add(1, Ordering::Relaxed);
        note_size(shared, captured.width, captured.height);
        if let Some(stats) = stats {
            stats.frames_captured.fetch_add(1, Ordering::Relaxed);
            stats.capture.record_us(nuvira_proto::now_us().saturating_sub(captured.captured_us));
        }
        let old = shared.slot.lock().expect("slot").replace(captured);
        if let Some(old) = old {
            shared.skipped.fetch_add(1, Ordering::Relaxed);
            if let Some(stats) = stats {
                stats.frames_skipped.fetch_add(1, Ordering::Relaxed);
            }
            shared.recycle(old.data);
        }
        shared.ready.notify_one();
    }
}

/// After the screen stops changing, the last image is encoded again this many times
/// (one every ~100 ms, while no new image arrives). Each pass spends the bitrate on
/// what the previous one left out, so text that came out blurry while things were
/// moving becomes sharp; once the image matches, the passes cost almost nothing.
/// Without this a still screen kept the quality of its first, hurried encoding
/// (first Internet test: unreadable text on a still screen).
const REFINE_FRAMES: u32 = 15;

/// A new viewer area is applied once it has stayed the same this long: while a window
/// is being resized the encoder is not restarted at every step.
const VIEW_SETTLE: Duration = Duration::from_millis(300);

/// After a change of the encoded size, the time after which the memory freed
/// meanwhile is given back to the system (see [`release_freed_memory`]).
const TRIM_AFTER_RESIZE: Duration = Duration::from_secs(2);

/// Linux (glibc): gives back to the system the free memory kept in the
/// allocator's arenas. A change of resolution frees the capture, scaling and
/// encoder buffers of the old size, megabytes each, scattered over the arenas
/// of several threads, which glibc keeps: an X11 agent (Mint VM) went from 89
/// to 294 MB resident through 3x29 changes with 52-60 MB in use all along
/// (malloc_info); trimmed it stays at 130-185 MB. What was left is the free top
/// of the threads' arenas, which `malloc_trim` does not touch: see
/// [`fixed_allocator_thresholds`]. Elsewhere nothing.
fn release_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: takes the allocator's own locks; frees nothing in use.
        let released = unsafe { libc::malloc_trim(0) };
        tracing::debug!(released, "freed memory given back to the system");
    }
}

/// Blocks from this size up get memory of their own from the system, given back
/// when freed (glibc's `M_MMAP_THRESHOLD`).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MMAP_THRESHOLD: libc::c_int = 1024 * 1024;

/// Linux (glibc): fixed thresholds of the allocator for a process that runs the
/// agent, set at its start before other threads. By default glibc raises its
/// mmap threshold to the size of each large block freed (up to 32 MiB) and the
/// threshold for giving back the free top of a heap to twice that: after the
/// first frames the buffers of a screen (8 MB at 1080p) come from the threads'
/// arenas, and the free top they leave there when the resolution changes (tens
/// of MB per arena) stays resident, since `malloc_trim` gives back the free
/// blocks inside the arenas but not the top of the threads' arenas. X11 agent,
/// Mint VM, 3x29 changes of resolution: anonymous memory 66 → 140 MiB with ~76
/// MiB in use, and `malloc_trim(0)` called by hand afterwards released nothing;
/// with the threshold fixed at 1 MiB 57 → 60 MiB, the same CPU while the screen
/// changes and no more mmap/munmap calls (the large buffers are reused, not
/// made at every frame). Left alone when the environment sets it
/// (`GLIBC_TUNABLES` with `glibc.malloc.mmap_threshold`, `MALLOC_MMAP_THRESHOLD_`).
/// Elsewhere nothing.
pub fn fixed_allocator_thresholds() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let tunables = std::env::var("GLIBC_TUNABLES").unwrap_or_default();
        if tunables.contains("glibc.malloc.mmap_threshold")
            || std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_some()
        {
            return;
        }
        // SAFETY: called at the start of the process, before other threads.
        unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, MMAP_THRESHOLD) };
    }
}

/// Viewer area packed in an `AtomicU64` (width in the high half, 0 = full size).
pub fn pack_view(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | height as u64
}

/// Size at which a `width`x`height` screen is encoded for a viewer area `view`
/// (packed, 0 = full size) by an encoder that takes up to `limit`
/// ([`VideoEncoder::max_size`]: OpenH264 stops at 3840x2160, the hardware
/// encoders at 4096): reduced to fit both, aspect kept, even sizes; never larger
/// than the screen.
pub fn encoded_size(width: u32, height: u32, view: u64, limit: SizeLimit) -> (u32, u32) {
    nuvira_codec::encoded_size(width, height, ((view >> 32) as u32, view as u32), limit)
}

/// macOS gives an ordinary thread's timers a leeway of about half the time asked
/// (Mac mini M4, macOS 27: 12 ms of sleep lasted 17), so the pause between frames
/// became 17.8 ms instead of 12 and sessions stayed at 47 fps with any encoder.
/// A time-constraint thread (Apple's policy for audio and video) sleeps exactly;
/// one that exceeds its computation is only demoted by the kernel.
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc's mach items point to the mach2 crate; these few are enough here.
fn precise_timers() {
    let mut timebase = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: plain calls on this thread with a filled policy of the right count.
    unsafe {
        libc::mach_timebase_info(&mut timebase);
        if timebase.numer == 0 {
            return;
        }
        let ticks = |ms: f64| (ms * 1e6 * timebase.denom as f64 / timebase.numer as f64) as u32;
        let mut policy = libc::thread_time_constraint_policy {
            period: ticks(1000.0 / 60.0),
            computation: ticks(8.0),
            constraint: ticks(1000.0 / 60.0),
            preemptible: 1,
        };
        let thread = libc::mach_thread_self();
        let result = libc::thread_policy_set(
            thread,
            libc::THREAD_TIME_CONSTRAINT_POLICY as libc::thread_policy_flavor_t,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
        if result != 0 {
            warn!("encoding thread: time-constraint policy refused ({result}), the frame pace may be slower");
        }
    }
}

fn encode_loop(
    shared: &Shared,
    mut encoder: Box<dyn VideoEncoder>,
    frames: &mpsc::Sender<VideoFrame>,
    controls: &Controls,
) {
    let Controls { max_fps, keyframe, bitrate, view, stats: run_stats } = controls;
    // Only to wait on two things at once while handing a frame over.
    let waiting = match tokio::runtime::Builder::new_current_thread().build() {
        Ok(runtime) => runtime,
        Err(e) => return warn!("encoding thread: {e}"),
    };
    let mut applied_bitrate = bitrate.load(Ordering::Relaxed);
    let mut applied_fps = 0;
    let mut applied_view = view.load(Ordering::Relaxed);
    let mut pending_view: Option<(u64, Instant)> = None;
    let mut encoded_at = (0, 0);
    // Reduced image for the encoders that take it from RAM.
    let mut scaled = Vec::new();
    // A DMA-BUF picture read into RAM, when the encoder does not import it.
    #[cfg(target_os = "linux")]
    let (mut dmabuf_ram, mut dmabuf_warned) = (Vec::new(), false);
    // macOS: a picture read back from its pixel buffer, when the encoder does not
    // take the buffer (OpenH264); kept so its memory is reused frame after frame.
    #[cfg(target_os = "macos")]
    let mut mac_read: Option<Captured> = None;
    let mut last_encoded = Instant::now() - Duration::from_secs(1);
    // Diagnosis: the first frame encoded, an encoder that takes nothing for long.
    let mut first_encoded = false;
    let mut not_ready_since: Option<Instant> = None;
    let mut not_ready_told = false;
    // Last encoded image: used to make a keyframe again on a still screen.
    let mut last: Option<Captured> = None;
    let mut seq = 0u64;
    let mut stats = Stats::default();
    // Frames left to refine a still screen (see REFINE_FRAMES).
    let mut refine_left = 0u32;
    // Encoding errors in a row (see `Failures`).
    let mut failures = Failures::default();
    // When the memory freed by a change of size goes back to the system.
    let mut trim_at: Option<Instant> = None;

    while !shared.stop.load(Ordering::Relaxed) {
        // Frames-per-second limit: meanwhile the slot is updated with the most recent image.
        let t_loop = Instant::now();
        if trim_at.is_some_and(|at| t_loop >= at) {
            trim_at = None;
            release_freed_memory();
        }
        let min_interval = Duration::from_secs(1) / max_fps.load(Ordering::Relaxed).max(1);
        let wait = min_interval.saturating_sub(last_encoded.elapsed());
        // A pending keyframe goes out at once, unless encoding is failing: then the
        // pace is kept, or a failing encoder would be retried at full speed (VID-M1).
        if !wait.is_zero() && (!keyframe.load(Ordering::Relaxed) || failures.failing()) {
            std::thread::sleep(wait);
        }

        let slept = t_loop.elapsed();
        // The image is taken only when the encoder can accept it: that way it is the freshest.
        let t_ready = Instant::now();
        match encoder.wait_ready(Duration::from_millis(100)) {
            Ok(true) => not_ready_since = None,
            Ok(false) => {
                let since = *not_ready_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_secs(3) && !std::mem::replace(&mut not_ready_told, true) {
                    warn!(first_encoded, "the encoder has asked for no picture for 3 s");
                }
                if since.elapsed() >= GIVEN_UP {
                    shared.failed.store(true, Ordering::Relaxed);
                }
                continue;
            }
            Err(e) => {
                warn!("encoder not available: {e:#}");
                break;
            }
        }
        let waited_ready = t_ready.elapsed();
        let t_slot = Instant::now();
        let fresh = {
            let slot = shared.slot.lock().expect("slot");
            let (mut slot, _) = shared
                .ready
                .wait_timeout_while(slot, Duration::from_millis(100), |s| {
                    s.is_none() && !shared.stop.load(Ordering::Relaxed)
                })
                .expect("slot");
            slot.take()
        };
        let waited_slot = t_slot.elapsed();
        let target = bitrate.load(Ordering::Relaxed);
        if target != applied_bitrate {
            encoder.set_bitrate(target);
            applied_bitrate = target;
        }
        let fps = max_fps.load(Ordering::Relaxed);
        if fps != applied_fps {
            encoder.set_max_fps(fps);
            applied_fps = fps;
        }
        let requested = view.load(Ordering::Relaxed);
        if requested == applied_view {
            pending_view = None;
        } else {
            match pending_view {
                Some((v, since)) if v == requested && since.elapsed() >= VIEW_SETTLE => {
                    applied_view = requested;
                    pending_view = None;
                    // Re-encoded at the new size even if the screen is still.
                    keyframe.store(true, Ordering::Relaxed);
                }
                Some((v, _)) if v == requested => {}
                _ => pending_view = Some((requested, Instant::now())),
            }
        }
        let force_key = keyframe.load(Ordering::Relaxed);
        let repeat = fresh.is_none();
        if let Some(fresh) = fresh {
            if let Some(old) = last.replace(fresh) {
                shared.recycle(old.data);
            }
            refine_left = REFINE_FRAMES;
        } else if force_key {
            // Still screen and keyframe requested: the last image is encoded again.
        } else if refine_left > 0 {
            refine_left -= 1;
        } else {
            continue;
        }
        let Some(image) = &last else { continue };
        let size = encoded_size(image.width, image.height, applied_view, encoder.max_size());
        if size != encoded_at {
            info!("encoding {}x{} at {}x{}", image.width, image.height, size.0, size.1);
            encoded_at = size;
            // The buffers of the old size are freed over the next frames.
            trim_at = Some(Instant::now() + TRIM_AFTER_RESIZE);
        }

        let t = Instant::now();
        // A DMA-BUF picture: imported by the encoder, else read into RAM first.
        #[allow(unused_mut)]
        let mut imported: Option<anyhow::Result<Option<nuvira_codec::EncodedFrame>>> = None;
        #[cfg(target_os = "linux")]
        let mut read: Option<Captured> = None;
        #[cfg(target_os = "linux")]
        if let Some(buf) = &image.dmabuf {
            imported = encoder.encode_dmabuf(&dmabuf_image(buf), size, force_key);
            if imported.is_none() {
                // A tiled picture the encoder did not take (its import failed): the
                // CPU cannot read it either; the capture asks the compositor for
                // what the encoder still takes (linear) and this one is skipped.
                #[cfg(target_os = "linux")]
                if buf.modifier != nuvira_capture::dmabuf::MODIFIER_LINEAR {
                    nuvira_capture::set_dmabuf_modifiers(nuvira_codec::dmabuf_import_modifiers());
                    continue;
                }
                // The encoder takes no DMA-BUFs any more (rows it cannot read): the
                // capture goes to shared memory; this one is read into RAM.
                if nuvira_codec::dmabuf_import_modifiers().is_empty() {
                    nuvira_capture::set_dmabuf_modifiers(Vec::new());
                }
                let mut data = std::mem::take(&mut dmabuf_ram);
                if let Err(e) = buf.read(&mut data) {
                    if !std::mem::replace(&mut dmabuf_warned, true) {
                        warn!("DMA-BUF picture not readable: {e:#}");
                    }
                    continue;
                }
                read = Some(Captured {
                    width: buf.width,
                    height: buf.height,
                    stride: buf.width as usize * 4,
                    data,
                    captured_us: image.captured_us,
                    dmabuf: None,
                });
            }
        }
        #[cfg(target_os = "linux")]
        let image = read.as_ref().unwrap_or(image);
        // macOS: a GPU buffer to VideoToolbox, else read into RAM.
        #[cfg(target_os = "macos")]
        let mut read_back = false;
        #[cfg(target_os = "macos")]
        if let Some(buffer) = &image.pixel_buffer {
            imported = encoder.encode_pixel_buffer(buffer.as_ptr(), (image.width, image.height), size, force_key);
            if imported.is_none() {
                let row = image.width as usize * 4;
                // The previous read's buffer (the capture's spares are empty with
                // pixel buffers): no new allocation of a whole frame each time (VID-18).
                let mut data = mac_read.take().map(|r| r.data).unwrap_or_default();
                data.clear();
                data.reserve(image.height as usize * row);
                buffer.with_pixels(|bytes, stride| {
                    for y in 0..image.height as usize {
                        data.extend_from_slice(&bytes[y * stride..][..row]);
                    }
                });
                mac_read = Some(Captured {
                    width: image.width,
                    height: image.height,
                    stride: row,
                    data,
                    captured_us: image.captured_us,
                    pixel_buffer: None,
                });
                read_back = true;
            }
        }
        #[cfg(target_os = "macos")]
        let image = match read_back {
            true => mac_read.as_ref().unwrap_or(image),
            false => image,
        };
        let result = if let Some(result) = imported {
            result
        } else {
            match image_texture(image) {
            #[cfg(windows)]
            Some(texture) if encoder.accepts_textures() => {
                encoder.encode_texture(texture, (image.width, image.height), size, force_key)
            }
            _ => {
                let full = BgraImage {
                    width: image.width,
                    height: image.height,
                    stride: image.stride,
                    data: &image.data,
                };
                if size == (image.width, image.height) {
                    encoder.encode(&full, force_key)
                } else if let Some(result) = encoder.encode_scaled(&full, size, force_key) {
                    // Scaled by the encoder on the GPU (NVENC on Linux).
                    result
                } else {
                    nuvira_codec::convert::scale_bgra(&full, size.0 as usize, size.1 as usize, &mut scaled);
                    let (w, h) = size;
                    encoder.encode(
                        &BgraImage { width: w, height: h, stride: w as usize * 4, data: &scaled },
                        force_key,
                    )
                }
            }
            }
        };
        let encoded = match result {
            Ok(Some(e)) => e,
            Ok(None) => continue,
            Err(e) => {
                failures.failed(&e);
                if failures.given_up() {
                    shared.failed.store(true, Ordering::Relaxed);
                }
                // Retried at the frame rate, not at once.
                last_encoded = t;
                continue;
            }
        };
        failures.recovered();
        // The pace is measured from the start of encoding, not from its end.
        last_encoded = t;
        if !std::mem::replace(&mut first_encoded, true) {
            tracing::debug!(keyframe = encoded.keyframe, bytes = encoded.data.len(), "first frame encoded");
        }
        if encoded.keyframe {
            keyframe.store(false, Ordering::Relaxed);
            tracing::debug!("keyframe {} kB (requested: {force_key})", encoded.data.len() / 1024);
        }
        let encode_us = t.elapsed().as_micros() as u32;
        stats.add(encode_us, encoded.data.len());
        if let Some(s) = run_stats {
            s.encode.record_us(u64::from(encode_us));
            if encoded.keyframe {
                s.keyframes.fetch_add(1, Ordering::Relaxed);
            }
        }
        seq += 1;
        let msg = VideoFrame {
            seq,
            // A repeated image is still what is on screen now.
            capture_us: if repeat { nuvira_proto::now_us() } else { image.captured_us },
            encode_us,
            encoded_us: nuvira_proto::now_us(),
            keyframe: encoded.keyframe,
            data: encoded.data,
        };
        // Single-frame queue: if the network is slow capture is skipped instead of building up delay.
        let t_send = Instant::now();
        let sent = waiting.block_on(async {
            tokio::select! {
                sent = frames.send(msg) => sent.is_ok(),
                () = shared.stopping.notified() => false,
            }
        });
        if let Some(s) = run_stats {
            s.send_blocked_us.fetch_add(t_send.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        tracing::trace!(?slept, ?waited_ready, ?waited_slot, encode = ?t.elapsed().saturating_sub(t_send.elapsed()), send = ?t_send.elapsed(), "loop");
        if !sent {
            break;
        }
        stats.report(shared);
    }
}

/// An encoder that only fails, or takes no picture, for this long does not come back
/// by itself (Media Foundation's own way out, OpenH264, takes a few frames).
const GIVEN_UP: Duration = Duration::from_secs(5);

/// Encoding errors in a row: the first is logged, then one summary every
/// [`Failures::EVERY`] while they go on (a failing encoder used to log one per frame).
#[derive(Default)]
struct Failures {
    count: u64,
    unlogged: u64,
    logged_at: Option<Instant>,
    since: Option<Instant>,
}

impl Failures {
    const EVERY: Duration = Duration::from_secs(5);

    fn failing(&self) -> bool {
        self.count > 0
    }

    /// Nothing but errors for [`GIVEN_UP`].
    fn given_up(&self) -> bool {
        self.count > 2 && self.since.is_some_and(|since| since.elapsed() >= GIVEN_UP)
    }

    fn failed(&mut self, e: &anyhow::Error) {
        self.count += 1;
        self.since.get_or_insert_with(Instant::now);
        match self.logged_at {
            Some(at) if at.elapsed() < Self::EVERY => self.unlogged += 1,
            Some(_) => {
                warn!("encoding failed {} more times, last: {e:#}", self.unlogged + 1);
                (self.unlogged, self.logged_at) = (0, Some(Instant::now()));
            }
            None => {
                warn!("encoding failed: {e:#}");
                self.logged_at = Some(Instant::now());
            }
        }
    }

    fn recovered(&mut self) {
        if self.count > 0 {
            info!("encoding works again after {} failed frames", self.count);
            *self = Self::default();
        }
    }
}

#[cfg(windows)]
fn image_texture(image: &Captured) -> Option<&nuvira_codec::GpuTexture> {
    image.texture.as_ref()
}

/// The codec's description of a captured DMA-BUF.
#[cfg(target_os = "linux")]
fn dmabuf_image(buf: &nuvira_capture::dmabuf::DmaBuf) -> nuvira_codec::DmaBufImage {
    use std::os::fd::AsRawFd;
    nuvira_codec::DmaBufImage {
        fd: buf.fd.as_raw_fd(),
        width: buf.width,
        height: buf.height,
        drm_format: buf.drm_format,
        modifier: buf.modifier,
        offset: buf.offset,
        stride: buf.stride,
        size: buf.size,
    }
}

#[cfg(not(windows))]
fn image_texture(_image: &Captured) -> Option<&()> {
    None
}

#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    frames: u32,
    bytes: usize,
    encode_us: u64,
    captured_before: u64,
    skipped_before: u64,
}

impl Stats {
    fn add(&mut self, encode_us: u32, bytes: usize) {
        self.since.get_or_insert_with(Instant::now);
        self.frames += 1;
        self.bytes += bytes;
        self.encode_us += encode_us as u64;
    }

    fn report(&mut self, shared: &Shared) {
        let Some(since) = self.since else { return };
        let secs = since.elapsed().as_secs_f64();
        if secs < 5.0 {
            return;
        }
        let captured = shared.captured.load(Ordering::Relaxed);
        let skipped = shared.skipped.load(Ordering::Relaxed);
        info!(
            "{:.1} fps sent ({:.1} captured, {} skipped), encoding {:.1} ms/frame, {:.0} kbit/s",
            self.frames as f64 / secs,
            (captured - self.captured_before) as f64 / secs,
            skipped - self.skipped_before,
            self.encode_us as f64 / self.frames.max(1) as f64 / 1000.0,
            self.bytes as f64 * 8.0 / secs / 1000.0
        );
        *self = Stats { captured_before: captured, skipped_before: skipped, ..Default::default() };
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    /// The resolution changed at the computer (seen on Windows: the capture goes on
    /// at the new size and nobody told the viewer): told once the size differs from
    /// the first image's, however many images came before.
    #[test]
    fn a_new_screen_size_is_noticed() {
        let shared = Shared::default();
        assert_eq!(size_changed(&shared), None);
        note_size(&shared, 1366, 768);
        note_size(&shared, 1366, 768);
        assert_eq!(size_changed(&shared), None);
        note_size(&shared, 1024, 768);
        assert_eq!(size_changed(&shared), Some((1024, 768)));
        // Back to the size it started with: nothing to tell.
        note_size(&shared, 1366, 768);
        assert_eq!(size_changed(&shared), None);
    }

    #[test]
    fn sizes() {
        // The hardware encoders' limit (4096 on a side, level 5.1's area).
        let hw = |w, h, view| encoded_size(w, h, view, SizeLimit::DEFAULT);
        assert_eq!(hw(1920, 1080, 0), (1920, 1080));
        assert_eq!(hw(1920, 1080, pack_view(2560, 1440)), (1920, 1080));
        assert_eq!(hw(1920, 1080, pack_view(1280, 720)), (1280, 720));
        // Narrow window: the width decides, the aspect stays.
        assert_eq!(hw(1920, 1080, pack_view(960, 1000)), (960, 540));
        assert_eq!(hw(3840, 2160, pack_view(1500, 900)), (1500, 844));
        // Odd sizes become even, and never below 64.
        assert_eq!(hw(1920, 1080, pack_view(1001, 2000)), (1000, 562));
        assert_eq!(hw(1920, 1080, pack_view(10, 10)), (64, 64));
        // Beyond what the encoders take: all the screens of a Mac at the Retina
        // scale, two 4K screens side by side.
        assert_eq!(hw(6400, 2160, 0), (4096, 1382));
        assert_eq!(hw(7680, 2160, 0), (4096, 1152));
        assert_eq!(hw(6400, 2160, pack_view(1212, 682)), (1212, 408));
        // Within them: unchanged.
        assert_eq!(hw(4096, 2304, 0), (4096, 2304));
        assert_eq!(hw(3840, 2160, 0), (3840, 2160));
        // A 4K screen above a 1080p one: within the area in pixels at 3344x2822,
        // but 36,993 macroblocks, beyond level 5.1/5.2 (OpenH264 refused it).
        assert_eq!(hw(3840, 3240, 0), (3328, 2808));
        // A screen of that size itself, and an odd one just beyond.
        assert_eq!(hw(3360, 2808, 0), (3342, 2794));
        for (w, h) in [(3840, 3240), (3360, 2808), (2808, 3360), (4096, 2304), (5120, 2880), (6016, 3384)] {
            let (ew, eh) = hw(w, h, 0);
            assert!(SizeLimit::DEFAULT.fits(ew, eh), "{w}x{h} -> {ew}x{eh}");
            assert!(nuvira_codec::macroblocks(ew, eh) <= 36_864, "{w}x{h} -> {ew}x{eh}");
        }

        // OpenH264 (VID-1): 3840 on the long side, 2160 on the short one. These
        // sizes were encoded at 4096 wide before, which OpenH264 refuses at every
        // frame (no picture at all).
        let sw = |w, h, view| encoded_size(w, h, view, SizeLimit::OPENH264);
        assert_eq!(sw(3840, 2160, 0), (3840, 2160));
        assert_eq!(sw(2160, 3840, 0), (2160, 3840), "upright 4K");
        assert_eq!(sw(4096, 2304, 0), (3840, 2160));
        assert_eq!(sw(2304, 4096, 0), (2160, 3840));
        assert_eq!(sw(4096, 2160, 0), (3840, 2024), "DCI 4K");
        // Ultrawide, two QHD or two 4K screens side by side, a Mac's screens.
        assert_eq!(sw(5120, 1440, 0), (3840, 1080));
        assert_eq!(sw(7680, 2160, 0), (3840, 1080));
        assert_eq!(sw(6400, 2160, 0), (3840, 1296));
        assert_eq!(sw(6400, 2160, pack_view(1212, 682)), (1212, 408));
        assert_eq!(sw(1920, 1080, pack_view(1280, 720)), (1280, 720));
        for (w, h) in [(4096, 2304), (5120, 1440), (7680, 2160), (6400, 2160), (4096, 2160), (2304, 4096)] {
            let (ew, eh) = sw(w, h, 0);
            assert!(SizeLimit::OPENH264.fits(ew, eh), "{w}x{h} -> {ew}x{eh}");
        }
    }

    /// An ultrawide (or two QHD screens in "all screens") with the Software plan:
    /// OpenH264 refused the 4096x1152 picture of every frame (VID-1); now it gets
    /// 3840x1080.
    #[test]
    fn software_wider_than_3840() {
        let (tx, mut rx) = mpsc::channel(1);
        let (display, pipeline) = Pipeline::start(
            || Ok(Box::new(nuvira_capture::SyntheticCapturer::new(5120, 1440, 30)) as Box<dyn Capturer>),
            |gpu| nuvira_codec::create_encoder(nuvira_codec::EncoderPlan::Software, Default::default(), gpu),
            false,
            tx,
            Controls {
                max_fps: Arc::new(AtomicU32::new(30)),
                keyframe: Arc::new(AtomicBool::new(true)),
                bitrate: Arc::new(AtomicU32::new(4_000_000)),
                view: Arc::new(AtomicU64::new(0)),
                stats: None,
            },
        )
        .context("start")
        .unwrap();
        assert_eq!((display.width, display.height), (5120, 1440));
        let (frames_tx, frames) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Some(frame) = rx.blocking_recv() {
                if frames_tx.send(frame).is_err() {
                    break;
                }
            }
        });
        let first = frames.recv_timeout(Duration::from_secs(10)).expect("no frame from a 5120x1440 screen");
        assert!(first.keyframe);
        let mut decoder = nuvira_codec::OpenH264Decoder::new().unwrap();
        let yuv = nuvira_codec::VideoDecoder::decode(&mut decoder, &first.data).unwrap().expect("picture");
        assert_eq!((yuv.width, yuv.height), (3840, 1080));
        assert!(frames.recv_timeout(Duration::from_secs(10)).is_ok(), "no second frame");
        drop(pipeline);
    }

    /// OpenH264 behind a size check: it refuses pictures wider than `refuse_over`
    /// and then reports a limit below them, as a hardware encoder that refused a
    /// size does (Media Foundation, VID-2); `always_fail` refuses every frame.
    struct Picky {
        inner: nuvira_codec::OpenH264Encoder,
        refuse_over: u32,
        limit: SizeLimit,
        always_fail: bool,
        calls: Arc<AtomicU64>,
    }

    impl VideoEncoder for Picky {
        fn name(&self) -> &'static str {
            "picky"
        }

        fn max_size(&self) -> SizeLimit {
            self.limit
        }

        fn encode(&mut self, image: &BgraImage, force_keyframe: bool) -> Result<Option<nuvira_codec::EncodedFrame>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.always_fail {
                anyhow::bail!("broken encoder");
            }
            if image.width > self.refuse_over {
                self.limit = SizeLimit::sides(self.refuse_over, self.refuse_over * 9 / 16);
                anyhow::bail!("{}x{} refused", image.width, image.height);
            }
            self.inner.encode(image, force_keyframe)
        }
    }

    fn start_picky(
        refuse_over: u32,
        always_fail: bool,
        fps: u32,
    ) -> (Pipeline, mpsc::Receiver<VideoFrame>, Arc<AtomicU64>) {
        let (tx, rx) = mpsc::channel(1);
        let calls = Arc::new(AtomicU64::new(0));
        let c = calls.clone();
        let (_, pipeline) = Pipeline::start(
            || Ok(Box::new(nuvira_capture::SyntheticCapturer::new(1920, 1080, 60)) as Box<dyn Capturer>),
            move |_| {
                Ok(Box::new(Picky {
                    inner: nuvira_codec::OpenH264Encoder::new(Default::default())?,
                    refuse_over,
                    limit: SizeLimit::DEFAULT,
                    always_fail,
                    calls: c,
                }) as Box<dyn VideoEncoder>)
            },
            false,
            tx,
            Controls {
                max_fps: Arc::new(AtomicU32::new(fps)),
                keyframe: Arc::new(AtomicBool::new(true)),
                bitrate: Arc::new(AtomicU32::new(2_000_000)),
                view: Arc::new(AtomicU64::new(0)),
                stats: None,
            },
        )
        .context("start")
        .unwrap();
        (pipeline, rx, calls)
    }

    /// The session is dropped with the receiver still there and not read.
    #[test]
    fn stops_while_nobody_takes_the_frames() {
        let (pipeline, rx, _) = start_picky(u32::MAX, false, 60);
        // One frame in the channel, the next one waiting for a place.
        std::thread::sleep(Duration::from_millis(500));
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(pipeline);
            let _ = done_tx.send(());
        });
        assert!(done.recv_timeout(Duration::from_secs(5)).is_ok(), "waits for the receiver for ever");
        drop(rx);
    }

    /// An encoder that refuses the screen's size and reports a smaller limit:
    /// the next frames come at a size it takes (VID-2).
    #[test]
    fn encoder_refusing_a_size_gets_a_smaller_one() {
        let (pipeline, mut rx, calls) = start_picky(1280, false, 60);
        let frame = rx.blocking_recv().expect("no frame after the refusal");
        assert!(frame.keyframe);
        let mut decoder = nuvira_codec::OpenH264Decoder::new().unwrap();
        let yuv = nuvira_codec::VideoDecoder::decode(&mut decoder, &frame.data).unwrap().expect("picture");
        assert_eq!((yuv.width, yuv.height), (1280, 720));
        drop(pipeline);
        assert!(calls.load(Ordering::Relaxed) >= 2, "the refused frame was not tried");
    }

    /// The encoder hears the frame rate of the quality chosen during the session
    /// ("Sharp": 30 fps), before the next picture.
    #[test]
    fn the_encoder_follows_the_frame_rate() {
        struct Rate(nuvira_codec::OpenH264Encoder, Arc<AtomicU32>);
        impl VideoEncoder for Rate {
            fn name(&self) -> &'static str {
                "rate"
            }

            fn set_max_fps(&mut self, fps: u32) {
                self.1.store(fps, Ordering::Relaxed);
            }

            fn encode(&mut self, image: &BgraImage, key: bool) -> Result<Option<nuvira_codec::EncodedFrame>> {
                self.0.encode(image, key)
            }
        }
        let (told, max_fps) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(60)));
        let (tx, mut rx) = mpsc::channel(1);
        let controls = Controls {
            max_fps: max_fps.clone(),
            keyframe: Arc::new(AtomicBool::new(true)),
            bitrate: Arc::new(AtomicU32::new(1_000_000)),
            view: Arc::new(AtomicU64::new(0)),
            stats: None,
        };
        let t = told.clone();
        let (_, pipeline) = Pipeline::start(
            || Ok(Box::new(nuvira_capture::SyntheticCapturer::new(320, 180, 60)) as Box<dyn Capturer>),
            move |_| {
                let inner = nuvira_codec::OpenH264Encoder::new(Default::default())?;
                Ok(Box::new(Rate(inner, t)) as Box<dyn VideoEncoder>)
            },
            false,
            tx,
            controls,
        )
        .unwrap();
        rx.blocking_recv().expect("a frame");
        assert_eq!(told.load(Ordering::Relaxed), 60);
        max_fps.store(30, Ordering::Relaxed);
        // Those on their way, then one after the change.
        for _ in 0..4 {
            rx.blocking_recv().expect("a frame");
        }
        assert_eq!(told.load(Ordering::Relaxed), 30);
        drop(rx);
        drop(pipeline);
    }

    /// An encoder that fails every frame is retried at the frame rate, not as
    /// fast as the loop turns while a keyframe is pending (VID-M1).
    #[test]
    fn failing_encoder_keeps_the_pace() {
        let (pipeline, _rx, calls) = start_picky(u32::MAX, true, 10);
        std::thread::sleep(Duration::from_secs(2));
        drop(pipeline);
        let calls = calls.load(Ordering::Relaxed);
        // 10 fps for 2 s: about 20 attempts (the capture alone gives 60 images a second).
        assert!((10..=25).contains(&calls), "{calls} attempts in 2 s at 10 fps");
    }

    /// Broken on purpose: the capture loses its device after a picture, the encoder
    /// stops for good, or panics.
    struct Lost(nuvira_capture::SyntheticCapturer, bool);

    impl Capturer for Lost {
        fn display(&self) -> &Display {
            self.0.display()
        }

        fn next_frame(&mut self, timeout: Duration) -> Result<Option<&nuvira_capture::Frame>> {
            if std::mem::replace(&mut self.1, true) {
                return Err(anyhow!("DuplicateOutput: 0x887A0005").context(nuvira_capture::DeviceLost));
            }
            self.0.next_frame(timeout)
        }

        fn last_frame(&self) -> Option<&nuvira_capture::Frame> {
            None
        }
    }

    struct Closed(bool);

    impl VideoEncoder for Closed {
        fn name(&self) -> &'static str {
            "closed"
        }

        fn encode(&mut self, _: &BgraImage, _: bool) -> Result<Option<nuvira_codec::EncodedFrame>> {
            panic!("a driver's fault")
        }

        fn wait_ready(&mut self, _: Duration) -> Result<bool> {
            if self.0 { anyhow::bail!("encoder closed") } else { Ok(true) }
        }
    }

    /// Whether the pipeline says within `limit` that it must be opened again.
    fn fails(capturer: Box<dyn Capturer>, encoder: Box<dyn VideoEncoder>, limit: Duration) -> bool {
        let (tx, rx) = mpsc::channel(1);
        let controls = Controls {
            max_fps: Arc::new(AtomicU32::new(60)),
            keyframe: Arc::new(AtomicBool::new(true)),
            bitrate: Arc::new(AtomicU32::new(1_000_000)),
            view: Arc::new(AtomicU64::new(0)),
            stats: None,
        };
        let (_, pipeline) = Pipeline::start(|| Ok(capturer), |_| Ok(encoder), false, tx, controls).unwrap();
        let end = Instant::now() + limit;
        while !pipeline.failed() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let failed = pipeline.failed();
        drop(rx);
        drop(pipeline);
        failed
    }

    /// The session must notice a pipeline that gives no more pictures: a lost
    /// device, an encoder that stopped, a thread that ended.
    #[test]
    fn a_pipeline_that_stopped_says_so() {
        let source = || nuvira_capture::SyntheticCapturer::new(320, 180, 60);
        let encoder = || Box::new(nuvira_codec::OpenH264Encoder::new(Default::default()).unwrap());
        let second = Duration::from_secs(1);
        assert!(!fails(Box::new(source()), encoder(), second), "a good one");
        assert!(fails(Box::new(Lost(source(), false)), encoder(), 5 * second), "device lost");
        assert!(fails(Box::new(source()), Box::new(Closed(true)), 5 * second), "encoder closed");
        assert!(fails(Box::new(source()), Box::new(Closed(false)), 5 * second), "encoder panicked");
    }

    /// An encoder that only fails is given up after [`GIVEN_UP`], not before: Media
    /// Foundation's goes over to OpenH264 by itself.
    #[test]
    fn an_encoder_that_only_fails_is_given_up() {
        let (pipeline, _rx, _) = start_picky(u32::MAX, true, 10);
        std::thread::sleep(GIVEN_UP / 2);
        assert!(!pipeline.failed());
        std::thread::sleep(GIVEN_UP / 2 + Duration::from_secs(1));
        assert!(pipeline.failed());
    }

    #[test]
    fn produces_frames_and_stops() {
        let (tx, mut rx) = mpsc::channel(1);
        let keyframe = Arc::new(AtomicBool::new(true));
        let view = Arc::new(AtomicU64::new(0));
        let (display, pipeline) = Pipeline::start(
            || Ok(Box::new(nuvira_capture::SyntheticCapturer::new(320, 180, 60)) as Box<dyn Capturer>),
            |gpu| nuvira_codec::create_encoder(nuvira_codec::EncoderPlan::Software, Default::default(), gpu),
            false,
            tx,
            Controls {
                max_fps: Arc::new(AtomicU32::new(60)),
                keyframe,
                bitrate: Arc::new(AtomicU32::new(1_000_000)),
                view: view.clone(),
                stats: None,
            },
        )
        .context("start")
        .unwrap();
        assert_eq!((display.width, display.height), (320, 180));
        let first = rx.blocking_recv().expect("first frame");
        assert!(first.keyframe);
        assert!(rx.blocking_recv().is_some());

        // A smaller viewer area: after it settles a keyframe comes at the new size.
        view.store(pack_view(160, 90), Ordering::Relaxed);
        let mut decoder = nuvira_codec::OpenH264Decoder::new().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let size = loop {
            assert!(Instant::now() < deadline, "no frame at the new size");
            let frame = rx.blocking_recv().expect("frame");
            // Only keyframes: the stream is followed from the middle.
            if !frame.keyframe {
                continue;
            }
            if let Some(yuv) = nuvira_codec::VideoDecoder::decode(&mut decoder, &frame.data).unwrap()
                && (yuv.width, yuv.height) != (320, 180)
            {
                break (yuv.width, yuv.height);
            }
        };
        assert_eq!(size, (160, 90));
        drop(rx);
        drop(pipeline);
    }
}
