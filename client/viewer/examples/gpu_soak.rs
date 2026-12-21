//! Draws synthetic 1080p frames with the viewer's renderer as fast as it can (or
//! at a given rate), to measure whether its memory grows with the frames.
//!
//! `cargo run --release -p nuvira-viewer --example gpu_soak -- [seconds] [fps]`
//! (fps 0 = as fast as it goes). Every 5 s it prints the frames drawn, the
//! process's private memory (Windows: private bytes; Linux: anonymous memory)
//! and the bytes Rust code holds, so that growth in the graphics driver
//! (private memory grows, Rust's does not) shows apart from our own.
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
use winit::window::{Window, WindowId};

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
    frame: YuvFrame,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        // Small, in a corner and not activated: it does not take the focus.
        let attrs = Window::default_attributes()
            .with_title("NuviraHub - renderer soak")
            .with_inner_size(LogicalSize::new(480, 270))
            .with_position(LogicalPosition::new(0, 0))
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
                    row.fill(60);
                    row[bar..(bar + 16).min(w)].fill(235);
                }
                r.upload(&self.frame);
                r.render();
                self.frames += 1;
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
        frame,
    };
    event_loop.run_app(&mut app).expect("run");
}
