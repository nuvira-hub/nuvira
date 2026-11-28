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
    /// The windows, one per screen covered (main thread only).
    static WINDOWS: RefCell<Vec<Retained<NSWindow>>> = const { RefCell::new(Vec::new()) };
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
        crate::run(MainQueue { pieces: Vec::new() }, rx, area);
        std::process::exit(0);
    });
    app.run();
    std::process::exit(0);
}

fn make_window(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSWindow> {
    // SAFETY: plain window creation on the main thread; kept in WINDOWS.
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

/// A screen: left, top, width, height in global points, and its pixels per point.
type Screen = (f64, f64, f64, f64, f64);

/// The part of the drawings' picture one window shows: its frame in global points
/// (top-left origin) and the rectangle of the picture, in its pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Piece {
    points: (f64, f64, f64, f64),
    crop: (u32, u32, u32, u32),
}

/// The windows for the capture's pixels `area`, laid out as `nuvira_capture` does:
/// one screen streamed, its own pixels; all of them, each screen's position in
/// points times the largest scale, side by side. A window cannot span screens on
/// macOS (each screen has its own Spaces): one window per screen covered.
fn pieces(screens: &[Screen], area: Area) -> Vec<Piece> {
    let most = screens.iter().map(|s| s.4).fold(1.0, f64::max);
    if let Some(s) = screens.iter().find(|s| {
        (s.0 * most) as i32 == area.left
            && (s.1 * most) as i32 == area.top
            && (s.2 * s.4) as u32 == area.width
    }) {
        return vec![Piece { points: (s.0, s.1, s.2, s.3), crop: (0, 0, area.width, area.height) }];
    }
    screens
        .iter()
        .filter_map(|s| {
            // The screen in the picture's pixels.
            let l = (s.0 * most).round() as i64 - area.left as i64;
            let t = (s.1 * most).round() as i64 - area.top as i64;
            let (w, h) = ((s.2 * most).round() as i64, (s.3 * most).round() as i64);
            let (x0, y0) = (l.max(0), t.max(0));
            let (x1, y1) = ((l + w).min(area.width as i64), (t + h).min(area.height as i64));
            (x1 > x0 && y1 > y0).then(|| Piece {
                points: (
                    s.0 + (x0 - l) as f64 / most,
                    s.1 + (y0 - t) as f64 / most,
                    (x1 - x0) as f64 / most,
                    (y1 - y0) as f64 / most,
                ),
                crop: (x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32),
            })
        })
        .collect()
}

fn screens() -> Vec<Screen> {
    CGDisplay::active_displays()
        .unwrap_or_default()
        .into_iter()
        .map(|id| {
            let d = CGDisplay::new(id);
            let b = d.bounds();
            let pixels = d.display_mode().map_or(0, |m| m.pixel_width()).max(d.pixels_wide());
            let scale = (pixels as f64 / b.size.width.max(1.0)).max(1.0);
            (b.origin.x, b.origin.y, b.size.width, b.size.height, scale)
        })
        .collect()
}

/// Cocoa's frame (origin at the bottom left of the main screen) of global points.
fn cocoa_frame((x, y, w, h): (f64, f64, f64, f64)) -> NSRect {
    let main_height = CGDisplay::main().bounds().size.height;
    NSRect::new(NSPoint::new(x, main_height - y - h), NSSize::new(w, h))
}

/// The helper's [`Surface`]: every step done on the main thread.
struct MainQueue {
    pieces: Vec<Piece>,
}

fn on_main(work: impl FnOnce(MainThreadMarker, &mut Vec<Retained<NSWindow>>) + Send + 'static) {
    dispatch2::DispatchQueue::main().exec_async(move || {
        // SAFETY: work given to the main queue runs on the main thread.
        let mtm = unsafe { MainThreadMarker::new_unchecked() };
        WINDOWS.with_borrow_mut(|windows| work(mtm, windows));
    });
}

impl Surface for MainQueue {
    fn place(&mut self, area: Area) {
        self.pieces = pieces(&screens(), area);
        let frames: Vec<_> = self.pieces.iter().map(|p| p.points).collect();
        on_main(move |mtm, windows| {
            for w in windows.drain(..) {
                w.close();
            }
            *windows = frames.into_iter().map(|f| make_window(mtm, cocoa_frame(f))).collect();
        });
    }

    fn show(&mut self, pixmap: &Pixmap) {
        let parts: Vec<(Arc<Vec<u8>>, u32, u32)> = self
            .pieces
            .iter()
            .map(|p| {
                let (x, y, w, h) = p.crop;
                let part = tiny_skia::IntRect::from_xywh(x as i32, y as i32, w, h)
                    .and_then(|r| pixmap.clone_rect(r));
                match part {
                    Some(part) => (Arc::new(part.data().to_vec()), part.width(), part.height()),
                    None => (Arc::new(vec![0; 4]), 1, 1),
                }
            })
            .collect();
        on_main(move |_, windows| {
            for (window, (data, w, h)) in windows.iter().zip(parts) {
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
            }
        });
    }

    fn hide(&mut self) {
        on_main(|_, windows| {
            for w in windows.iter() {
                w.orderOut(None);
            }
        });
    }

    fn pump(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_screens_get_a_window_each() {
        // Main 1920x1080 at scale 1, a Retina 1280x720 points to its right.
        let screens = [(0.0, 0.0, 1920.0, 1080.0, 1.0), (1920.0, 0.0, 1280.0, 720.0, 2.0)];
        let p = pieces(&screens, Area { left: 0, top: 0, width: 6400, height: 2160 });
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], Piece { points: (0.0, 0.0, 1920.0, 1080.0), crop: (0, 0, 3840, 2160) });
        assert_eq!(p[1], Piece { points: (1920.0, 0.0, 1280.0, 720.0), crop: (3840, 0, 2560, 1440) });
        // One screen: that screen's own pixels.
        let one = pieces(&screens, Area { left: 3840, top: 0, width: 2560, height: 1440 });
        assert_eq!(one, vec![Piece { points: (1920.0, 0.0, 1280.0, 720.0), crop: (0, 0, 2560, 1440) }]);
        let main = pieces(&screens, Area { left: 0, top: 0, width: 1920, height: 1080 });
        assert_eq!(main.len(), 1);
        assert_eq!(main[0].points, (0.0, 0.0, 1920.0, 1080.0));
    }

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
