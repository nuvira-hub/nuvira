//! Draws synthetic 1080p frames with the viewer's renderer as fast as it can (or
//! at a given rate), to measure whether its memory grows with the frames.
//!
//! `cargo run --release -p nuvira-viewer --example gpu_soak -- [seconds] [fps]`
//! (fps 0 = as fast as it goes). Every 5 s it prints the frames drawn, the
//! process's private memory (Windows: private bytes; Linux: anonymous memory)
//! and the bytes Rust code holds, so that growth in the graphics driver
//! (private memory grows, Rust's does not) shows apart from our own.
//! A third argument loses the graphics card (Windows) every so many seconds, as a
//! driver that restarts does: "drawn" then says whether the picture is on the screen.
//! `NUVIRA_RENDERER=cpu|gpu` and `WGPU_BACKEND` as in the viewer.

#![allow(dead_code)]

#[path = "../src/cpu.rs"]
mod cpu;
#[path = "../src/render.rs"]
mod render;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use nuvira_codec::YuvFrame;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId, WindowLevel};

/// Bytes allocated by Rust code and not freed yet.
static LIVE: AtomicI64 = AtomicI64::new(0);

struct Counting;

// SAFETY: the system allocator, counting the sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size() as i64, Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size() as i64, Ordering::Relaxed);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        LIVE.fetch_add(n as i64 - l.size() as i64, Ordering::Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct App {
    until: Instant,
    started: Instant,
    every: Option<Duration>,
    next: Instant,
    frames: u64,
    last_print: Instant,
    window: Option<Arc<Window>>,
    renderer: Option<render::Renderer>,
    lose: Option<Duration>,
    /// Another grey after each loss: the last picture of the lost card is not enough.
    losses: u8,
    next_loss: Instant,
    frame: YuvFrame,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        // Small, in a corner and not activated: it does not take the focus.
        let attrs = Window::default_attributes()
            .with_title("NuviraHub - renderer soak")
            .with_inner_size(LogicalSize::new(480, 270))
            .with_position(LogicalPosition::new(0, 0))
            // What is on the screen is looked at: not under another window.
            .with_window_level(match self.lose {
                Some(_) => WindowLevel::AlwaysOnTop,
                None => WindowLevel::Normal,
            })
            .with_active(false);
        let window = Arc::new(el.create_window(attrs).expect("window"));
        let (renderer, info) = render::Renderer::new(window.clone()).expect("renderer");
        println!("renderer: {info}");
        self.renderer = Some(renderer);
        window.request_redraw();
        self.window = Some(window);
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(s) => {
                if let Some(r) = &mut self.renderer {
                    r.resize(s.width, s.height);
                }
            }
            WindowEvent::RedrawRequested => {
                let now = Instant::now();
                if now > self.until {
                    self.print();
                    el.exit();
                    return;
                }
                let Some(r) = &mut self.renderer else { return };
                if let Some(every) = self.every {
                    if now < self.next {
                        el.set_control_flow(ControlFlow::WaitUntil(self.next));
                        return;
                    }
                    self.next += every;
                }
                // A moving bar, so each frame differs.
                let w = self.frame.width as usize;
                let bar = (self.frames as usize * 8) % w;
                for row in self.frame.y.chunks_mut(w) {
                    row.fill(60 + 20 * self.losses);
                    row[bar..(bar + 16).min(w)].fill(235);
                }
                r.upload(&self.frame);
                r.render();
                self.frames += 1;
                if let Some(info) = r.recover() {
                    println!("lost at {:?}, renderer: {info}", self.started.elapsed());
                }
                #[cfg(windows)]
                if let Some(every) = self.lose.filter(|_| now > self.next_loss) {
                    self.next_loss = now + every;
                    println!("drawn: {}", self.window.as_deref().is_some_and(|w| drawn(w, 60 + 20 * self.losses)));
                    self.losses = (self.losses + 1) % 5;
                    println!("losing the graphics card");
                    r.lose_card();
                }
                if now.duration_since(self.last_print) >= Duration::from_secs(5) {
                    self.last_print = now;
                    self.print();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _el: &ActiveEventLoop) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }
}

/// Whether the grey picture of this brightness is what the window shows, as Windows composes it (its
/// child windows included; also with the screen locked).
#[cfg(windows)]
fn drawn(window: &Window, luma: u8) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetPixel, ReleaseDC,
        SelectObject,
    };
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PW_CLIENTONLY, PrintWindow};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    /// `PW_RENDERFULLCONTENT`: what Direct3D draws too.
    const FULL: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
    let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|h| h.as_raw()) else { return false };
    let size = window.inner_size();
    let expected = ((f32::from(luma) - 16.0) * 1.164383).round() as u8;
    // SAFETY: a bitmap of the window's size, released with its device context.
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, size.width as i32, size.height as i32);
        let old = SelectObject(dc, bitmap.into());
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        let printed = PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(PW_CLIENTONLY.0 | FULL.0)).as_bool();
        let grey = (1..8).all(|i| {
            let at = (size.width as i32 * i / 8, size.height as i32 / 2);
            let [r, g, b, _] = GetPixel(dc, at.0, at.1).0.to_le_bytes();
            [r, g, b].iter().all(|c| c.abs_diff(expected) <= 3 || *c > 200)
        });
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        printed && grey
    }
}

impl App {
    fn print(&self) {
        let t = self.started.elapsed().as_secs_f64();
        println!(
            "t={t:.0} frames={} private_kb={} rust_live={}",
            self.frames,
            private_kb(),
            LIVE.load(Ordering::Relaxed)
        );
    }
}

/// Private bytes of this process, in KiB.
#[cfg(windows)]
fn private_kb() -> u64 {
    /// PROCESS_MEMORY_COUNTERS_EX.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        sizes: [usize; 8],
        private_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
    // SAFETY: a correctly sized PROCESS_MEMORY_COUNTERS_EX for this process.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.private_usage / 1024) as u64
}

/// Anonymous memory of this process, in KiB.
#[cfg(not(windows))]
fn private_kb() -> u64 {
    std::fs::read_to_string("/proc/self/smaps_rollup")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Anonymous:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    let fps: u64 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let lose = std::env::args().nth(3).and_then(|s| s.parse().ok()).map(Duration::from_secs);
    let (w, h) = (1920u32, 1080u32);
    let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
    // The struct update fills the macOS and Windows fields.
    #[cfg_attr(target_os = "linux", allow(clippy::needless_update))]
    let frame = YuvFrame {
        width: w,
        height: h,
        y: vec![60; (w * h) as usize],
        u: vec![128; cw * ch],
        v: vec![128; cw * ch],
        ..Default::default()
    };
    let event_loop = EventLoop::new().expect("event loop");
    event_loop.set_control_flow(ControlFlow::Poll);
    let now = Instant::now();
    let mut app = App {
        until: now + Duration::from_secs(secs),
        started: now,
        every: (fps > 0).then(|| Duration::from_micros(1_000_000 / fps)),
        next: now,
        frames: 0,
        last_print: now,
        window: None,
        renderer: None,
        lose,
        losses: 0,
        next_loss: now + lose.unwrap_or_default(),
        frame,
    };
    event_loop.run_app(&mut app).expect("run");
}
