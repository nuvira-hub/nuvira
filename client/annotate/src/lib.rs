//! The technician's drawings on the controlled computer's screen (A8): the
//! viewer sends them (`Annotation`), the agent shows them in a transparent window
//! on top of everything, which mouse and keyboard go through, so that the person
//! at the PC sees them and they are in the picture too. They fade away a few
//! seconds after they are finished, unless the technician keeps them.
//!
//! - Windows: a layered topmost window (`WS_EX_LAYERED | WS_EX_TRANSPARENT`),
//!   per-pixel alpha with `UpdateLayeredWindow`, on a thread of its own.
//! - Linux, X11: an override-redirect window with an ARGB visual and no input
//!   region (XShape); without a compositor, its shape follows the drawings.
//! - macOS: a borderless window at the screen saver's level that ignores the
//!   mouse, on every Space. AppKit wants a main thread, which the agent's is not:
//!   this same program runs again as a helper (`--nuvira-annotate`), fed on its
//!   standard input, as the wallpaper's black windows.
//! - Linux, Wayland with layer-shell (KDE Plasma, wlroots): an overlay-layer
//!   surface with no input region. Without it (GNOME): the X11 window through
//!   XWayland, which Mutter keeps above the Wayland windows (override-redirect)
//!   and puts in its screen cast; none without XWayland.

mod board;
mod font;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

use std::sync::mpsc;
use std::time::{Duration, Instant};

pub use board::Board;
use nuvira_proto::v1::Annotation;
use tiny_skia::Pixmap;

/// Where the picture streamed is on the screen, in physical pixels (as the input's
/// `ScreenRect`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// Whether drawings can be shown here.
pub fn available() -> bool {
    #[cfg(windows)]
    return true;
    #[cfg(target_os = "linux")]
    return if wayland_session() { wayland::available() || xwayland() } else { x11::available() };
    #[cfg(target_os = "macos")]
    // The sign-in screen's agent (root) has no person's desktop.
    // SAFETY: getuid has no preconditions.
    return unsafe { libc_getuid() } != 0;
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    return false;
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

/// A Wayland session (where an X client's window would be under the others).
#[cfg(target_os = "linux")]
fn wayland_session() -> bool {
    // Tests: the X11 window also under XWayland.
    if std::env::var("NUVIRA_ANNOTATE_BACKEND").is_ok_and(|b| b == "x11") {
        return false;
    }
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
}

/// GNOME on Wayland: XWayland is there (started on demand by Mutter).
#[cfg(target_os = "linux")]
fn xwayland() -> bool {
    std::env::var_os("DISPLAY").is_some()
}

pub(crate) enum Command {
    Draw(Annotation),
    Area(Area),
}

/// The window with the drawings of one session; it closes when dropped.
pub struct Overlay {
    #[cfg(not(target_os = "macos"))]
    tx: mpsc::Sender<Command>,
    #[cfg(target_os = "macos")]
    helper: macos::Helper,
}

impl Overlay {
    pub fn start(area: Area) -> anyhow::Result<Self> {
        #[cfg(not(target_os = "macos"))]
        {
            let (tx, rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::channel();
            std::thread::Builder::new().name("annotations".into()).spawn(move || {
                let started = |surface: anyhow::Result<()>| {
                    let _ = ready_tx.send(surface);
                };
                #[cfg(windows)]
                match windows::Window::new(area) {
                    Ok(surface) => {
                        started(Ok(()));
                        run(surface, rx, area);
                    }
                    Err(e) => started(Err(e)),
                }
                #[cfg(target_os = "linux")]
                if wayland_session() && wayland::available() {
                    match wayland::Window::new(area) {
                        Ok(surface) => {
                            started(Ok(()));
                            run(surface, rx, area);
                        }
                        Err(e) => started(Err(e)),
                    }
                } else {
                    match x11::Window::new(area) {
                        Ok(surface) => {
                            started(Ok(()));
                            run(surface, rx, area);
                        }
                        Err(e) => started(Err(e)),
                    }
                }
            })?;
            ready_rx.recv().map_err(|_| anyhow::anyhow!("annotation window thread"))??;
            Ok(Self { tx })
        }
        #[cfg(target_os = "macos")]
        Ok(Self { helper: macos::Helper::start(area)? })
    }

    pub fn draw(&self, annotation: Annotation) {
        self.send(Command::Draw(annotation));
    }

    /// The picture streamed changed (another screen, another resolution).
    pub fn set_area(&self, area: Area) {
        self.send(Command::Area(area));
    }

    fn send(&self, command: Command) {
        #[cfg(not(target_os = "macos"))]
        let _ = self.tx.send(command);
        #[cfg(target_os = "macos")]
        self.helper.send(command);
    }
}

/// macOS: runs this program as the helper when asked (`--nuvira-annotate`), and
/// does not return then. Called first thing by the program.
pub fn helper_if_asked() {
    #[cfg(target_os = "macos")]
    if std::env::args().nth(1).as_deref() == Some(macos::ARG) {
        macos::run_helper();
    }
}

/// What a window of a system does for [`run`].
pub(crate) trait Surface {
    /// Covers `area`.
    fn place(&mut self, area: Area);
    /// The picture's size when the system decides it (a layer-shell surface).
    fn size(&self) -> Option<(u32, u32)> {
        None
    }
    /// Shows this picture (premultiplied RGBA, the size of the area).
    fn show(&mut self, pixmap: &Pixmap);
    fn hide(&mut self);
    /// Handles the system's events of the window, briefly.
    fn pump(&mut self);
}

/// The drawings of a session, until the commands' channel closes.
pub(crate) fn run(mut surface: impl Surface, rx: mpsc::Receiver<Command>, mut area: Area) {
    let mut board = Board::new();
    let mut dirty = false;
    let mut shown = false;
    let mut last_render = Instant::now() - Duration::from_secs(1);
    // At most this often, also while drawings stream in.
    const FRAME: Duration = Duration::from_millis(16);
    surface.place(area);
    loop {
        let now = Instant::now();
        let wait = if dirty {
            FRAME.saturating_sub(now.duration_since(last_render))
        } else {
            board.next_change(now).unwrap_or(Duration::from_millis(250)).min(Duration::from_millis(30))
        };
        let mut commands = Vec::new();
        match rx.recv_timeout(wait) {
            Ok(c) => commands.push(c),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        commands.extend(rx.try_iter());
        let now = Instant::now();
        for command in commands {
            match command {
                Command::Draw(a) => board.apply(&a, now),
                Command::Area(a) if a != area => {
                    area = a;
                    surface.place(area);
                }
                Command::Area(_) => {}
            }
            dirty = true;
        }
        surface.pump();
        if board.next_change(now).is_some_and(|d| d <= Duration::from_millis(40)) {
            dirty = true;
        }
        if !dirty || now.duration_since(last_render) < FRAME {
            continue;
        }
        dirty = false;
        last_render = now;
        if !board.prune(now) {
            if shown {
                surface.hide();
                shown = false;
            }
            continue;
        }
        let (w, h) = surface.size().unwrap_or((area.width, area.height));
        if let Some(pixmap) = board.render(w, h, now) {
            surface.show(&pixmap);
            shown = true;
        }
    }
    surface.hide();
}
