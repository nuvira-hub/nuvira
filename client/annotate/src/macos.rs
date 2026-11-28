//! macOS: a borderless window at the screen saver's level, clear, ignoring the
//! mouse, on every Space; its layer shows the drawings' picture. AppKit wants the
//! main thread, which the agent's is not: the agent starts this same program as a
//! helper (`--nuvira-annotate LEFT TOP WIDTH HEIGHT`) and writes the commands on
//! its standard input; the helper ends when that input closes (session over, or
//! agent gone). There, the drawings are drawn on a thread and the picture handed
//! to the main thread (the main dispatch queue under `NSApplication::run`).

use std::cell::RefCell;
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Mutex, mpsc};

use core_graphics::base::{kCGImageAlphaPremultipliedLast, kCGRenderingIntentDefault};
use core_graphics::color_space::CGColorSpace;
use core_graphics::data_provider::CGDataProvider;
use core_graphics::display::CGDisplay;
use core_graphics::image::CGImage;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use prost::Message;
use tiny_skia::Pixmap;

use crate::{Area, Command, Surface};

pub const ARG: &str = "--nuvira-annotate";
/// `NSScreenSaverWindowLevel`: above every window, the Dock and the menu bar.
const LEVEL: isize = 1000;

/// The agent's end: the helper process and its input.
pub struct Helper {
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Child>,
}

impl Helper {
    pub fn start(area: Area) -> anyhow::Result<Self> {
        let exe = std::env::current_exe()?;
        let mut child = std::process::Command::new(exe)
            .arg(ARG)
            .args([
                area.left.to_string(),
                area.top.to_string(),
                area.width.to_string(),
                area.height.to_string(),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take();
        Ok(Self { stdin: Mutex::new(stdin), child: Mutex::new(child) })
    }

    pub fn send(&self, command: Command) {
        let frame = encode(&command);
        if let Ok(mut stdin) = self.stdin.lock()
            && let Some(pipe) = stdin.as_mut()
            && pipe.write_all(&frame).and_then(|_| pipe.flush()).is_err()
        {
            *stdin = None;
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Its input closed: it ends; killed if it does not.
        if let Ok(mut stdin) = self.stdin.lock() {
            *stdin = None;
        }
        if let Ok(mut child) = self.child.lock() {
            for _ in 0..20 {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// One command: kind (1 drawing, 2 area), length (u32 LE), body.
fn encode(command: &Command) -> Vec<u8> {
    let (kind, body) = match command {
        Command::Draw(a) => (1u8, a.encode_to_vec()),
        Command::Area(a) => {
            let mut b = Vec::with_capacity(16);
            b.extend_from_slice(&a.left.to_le_bytes());
            b.extend_from_slice(&a.top.to_le_bytes());
            b.extend_from_slice(&a.width.to_le_bytes());
            b.extend_from_slice(&a.height.to_le_bytes());
            (2u8, b)
        }
    };
    let mut frame = vec![kind];
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn decode(input: &mut impl Read) -> Option<Command> {
    let mut head = [0u8; 5];
    input.read_exact(&mut head).ok()?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > 4 << 20 {
        return None;
    }
    let mut body = vec![0u8; len];
    input.read_exact(&mut body).ok()?;
    match head[0] {
        1 => nuvira_proto::v1::Annotation::decode(body.as_slice()).ok().map(Command::Draw),
        2 if len == 16 => {
            let n = |i: usize| [body[i], body[i + 1], body[i + 2], body[i + 3]];
            Some(Command::Area(Area {
                left: i32::from_le_bytes(n(0)),
                top: i32::from_le_bytes(n(4)),
                width: u32::from_le_bytes(n(8)),
                height: u32::from_le_bytes(n(12)),
            }))
        }
        _ => None,
    }
}

thread_local! {
    /// The window (main thread only).
    static WINDOW: RefCell<Option<Retained<NSWindow>>> = const { RefCell::new(None) };
}

/// The helper: never returns.
pub fn run_helper() -> ! {
    let Some(mtm) = MainThreadMarker::new() else {
        std::process::exit(2);
    };
    let args: Vec<i64> = std::env::args().skip(2).filter_map(|a| a.parse().ok()).collect();
    let area = match args.as_slice() {
        [l, t, w, h] => Area { left: *l as i32, top: *t as i32, width: *w as u32, height: *h as u32 },
        _ => std::process::exit(2),
    };
    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon, no menu bar.
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let window = make_window(mtm, frame_of(area));
    WINDOW.with_borrow_mut(|w| *w = Some(window));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        while let Some(command) = decode(&mut input) {
            if tx.send(command).is_err() {
                break;
            }
        }
        // The agent closed the input (or sent nonsense): the end.
        std::process::exit(0);
    });
    std::thread::spawn(move || {
        crate::run(MainQueue, rx, area);
        std::process::exit(0);
    });
    app.run();
    std::process::exit(0);
}

fn make_window(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSWindow> {
    // SAFETY: plain window creation on the main thread; kept in WINDOW.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setLevel(LEVEL);
    window.setOpaque(false);
    window.setBackgroundColor(Some(&NSColor::clearColor()));
    window.setHasShadow(false);
    window.setIgnoresMouseEvents(true);
    window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    if let Some(view) = window.contentView() {
        view.setWantsLayer(true);
    }
    window
}

/// The window's frame (Cocoa points, origin at the bottom left of the main
/// screen) for the capture's pixels `area`, laid out as `nuvira_capture` does:
/// each screen's position in points times the largest scale, its own pixels.
fn frame_of(area: Area) -> NSRect {
    let screens: Vec<(f64, f64, f64, f64, f64)> = CGDisplay::active_displays()
        .unwrap_or_default()
        .into_iter()
        .map(|id| {
            let d = CGDisplay::new(id);
            let b = d.bounds();
            let pixels = d.display_mode().map_or(0, |m| m.pixel_width()).max(d.pixels_wide());
            let scale = (pixels as f64 / b.size.width.max(1.0)).max(1.0);
            (b.origin.x, b.origin.y, b.size.width, b.size.height, scale)
        })
        .collect();
    let most = screens.iter().map(|s| s.4).fold(1.0, f64::max);
    // One screen streamed: that screen's points; all of them: at the largest scale.
    let one = screens.iter().find(|s| {
        (s.0 * most) as i32 == area.left
            && (s.1 * most) as i32 == area.top
            && (s.2 * s.4) as u32 == area.width
    });
    let (x, y, w, h) = match one {
        Some(s) => (s.0, s.1, s.2, s.3),
        None => (
            area.left as f64 / most,
            area.top as f64 / most,
            area.width as f64 / most,
            area.height as f64 / most,
        ),
    };
    let main_height = CGDisplay::main().bounds().size.height;
    NSRect::new(NSPoint::new(x, main_height - y - h), NSSize::new(w, h))
}

/// The helper's [`Surface`]: every step done on the main thread.
struct MainQueue;

fn on_main(work: impl FnOnce(&NSWindow) + Send + 'static) {
    dispatch2::DispatchQueue::main().exec_async(move || {
        WINDOW.with_borrow(|w| {
            if let Some(window) = w {
                work(window);
            }
        });
    });
}

impl Surface for MainQueue {
    fn place(&mut self, area: Area) {
        on_main(move |window| window.setFrame_display(frame_of(area), false));
    }

    fn show(&mut self, pixmap: &Pixmap) {
        let (w, h) = (pixmap.width(), pixmap.height());
        let data = Arc::new(pixmap.data().to_vec());
        on_main(move |window| {
            let provider = CGDataProvider::from_buffer(data);
            let image = CGImage::new(
                w as usize,
                h as usize,
                8,
                32,
                w as usize * 4,
                &CGColorSpace::create_device_rgb(),
                kCGImageAlphaPremultipliedLast,
                &provider,
                false,
                kCGRenderingIntentDefault,
            );
            if let Some(layer) = window.contentView().and_then(|v| v.layer()) {
                // SAFETY: a CGImage is an object the layer takes as its contents.
                unsafe {
                    let object = &*(foreign_types::ForeignType::as_ptr(&image) as *const AnyObject);
                    layer.setContents(Some(object));
                }
            }
            if !window.isVisible() {
                window.orderFrontRegardless();
            }
        });
    }

    fn hide(&mut self) {
        on_main(|window| window.orderOut(None));
    }

    fn pump(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_survive_the_pipe() {
        let a =
            nuvira_proto::v1::Annotation { id: 7, points: vec![0.5, 0.25], done: true, ..Default::default() };
        let mut bytes = encode(&Command::Draw(a.clone()));
        bytes.extend(encode(&Command::Area(Area { left: -10, top: 20, width: 300, height: 400 })));
        let mut input = bytes.as_slice();
        assert!(matches!(decode(&mut input), Some(Command::Draw(b)) if b == a));
        assert!(matches!(decode(&mut input), Some(Command::Area(r)) if r.left == -10 && r.height == 400));
        assert!(decode(&mut input).is_none());
    }
}
