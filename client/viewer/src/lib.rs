//! NuviraHub viewer — the window of the remote session.
//!
//! Connects to an agent by ID through nuvira-server (or directly in a LAN),
//! shows its screen with wgpu (or the CPU renderer) and sends mouse and keyboard.
//! The window title shows frames per second, capture→display latency, RTT and
//! bandwidth; the toolbar is at the top (`toolbar.rs`).

/// A line on the output, for the program that started the viewer (the NuviraHub
/// app reads `@connected`, `@recorded`, ...). Not `println!`: with the reader gone
/// (the app quit, or a script's pipe closed) it panics, and the session would end
/// with it, a recording perhaps not yet uploaded.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout().lock(), $($arg)*);
    }};
}

mod autosize;
mod camera;
mod cli;
mod cpu;
mod credentials;
mod drag_out;
mod drawing;
mod events;
mod filemanager;
mod keys;
mod net;
mod net_events;
mod mp4;
mod msgbox;
mod printing;
mod recorder;
mod render;
mod report;
mod scale;
mod session_stats;
mod terminal;
mod tools;
mod tunnels;
mod toolbar;
mod toolbar_actions;
mod upload;
#[cfg(target_os = "linux")]
mod wheel_x11;
#[cfg(windows)]
mod win_keys;
mod window_events;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nuvira_i18n::{t, tf};
use nuvira_proto::v1::{InputEvent, Key, input_event::Event};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, info};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

use crate::keys::AltGrFix;
use crate::net::{FrameSlot, NetEvent};
use crate::render::Renderer;
use crate::report::Report;

pub use cli::run;
pub use net::technician_id;

/// Smallest reduction (window / remote screen) at which the agent still sends its
/// whole screen in a fitted view: at most ~2.25 times the pixels of the window.
const WHOLE_SCREEN_FROM: f64 = 2.0 / 3.0;

/// The area to tell the agent for a fitted `window` showing a remote `screen`
/// (0x0 = unknown). A screen only somewhat larger than the window is asked whole
/// (0x0) and reduced here: the agents' video scalers (D3D11 video processor and the
/// like) drop and smear the strokes of small text, while the renderer averages
/// several samples per pixel (`render::taps`). Seen 2026-12-07 with a 1920x1080
/// screen in a maximised 1794x1008 window: mail text barely legible, sharp when the
/// same frame came whole. Much smaller windows keep the reduced picture, which saves
/// the agent's encoder and the network.
fn view_size_to_ask(window: (u32, u32), screen: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = screen;
    if sw == 0 || sh == 0 || window.0 == 0 || window.1 == 0 {
        return window;
    }
    let scale = (f64::from(window.0) / f64::from(sw)).min(f64::from(window.1) / f64::from(sh));
    if (WHOLE_SCREEN_FROM..1.0).contains(&scale) { (0, 0) } else { window }
}

/// The remote pointer as this viewer knows it (see `update_pointer`).
#[derive(Default)]
struct Pointer {
    shape: Option<render::CursorShape>,
    os: Option<winit::window::CustomCursor>,
    /// The shapes received, newest last (`Hello.cursor_cache`: the agent sends a
    /// shape once and then names it by its serial).
    kept: std::collections::VecDeque<(render::CursorShape, Option<winit::window::CustomCursor>)>,
    position: Option<(i32, i32, bool, u32)>,
    screen: (u32, u32),
    local: Option<(f32, f32)>,
}

/// The pointer `s` drawn with its hot spot at (`x`, `y`) on a remote screen of
/// `sw` x `sh` pixels: its rectangle as fractions of the image.
fn cursor_overlay(s: &render::CursorShape, x: i32, y: i32, sw: f32, sh: f32) -> render::CursorOverlay {
    render::CursorOverlay {
        shape: s.clone(),
        rect: [
            x.saturating_sub(s.hot_x as i32) as f32 / sw,
            y.saturating_sub(s.hot_y as i32) as f32 / sh,
            s.width as f32 / sw,
            s.height as f32 / sh,
        ],
    }
}

/// In place of a password, this prefix carries the ticket of a support request
/// (support queue): the viewer sends it as `Auth.support_ticket`.
pub const SUPPORT_TICKET: &str = "\u{1}support-ticket:";
/// Switch sides: serves a session of this computer's screen on the endpoint, with
/// the password, until it ends (the app sets it with its agent code; without it the
/// viewer does not offer switching sides).
pub type ReverseHost =
    fn(nuvira_transport::Endpoint, String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;
pub static REVERSE_HOST: std::sync::OnceLock<ReverseHost> = std::sync::OnceLock::new();

/// This program is the window of switched sides (`--reverse-window`), started by
/// the agent of a controlled computer: it shows the technician's screen and
/// sends the keyboard and the mouse, nothing else of this computer (no
/// clipboard, files, printing, microphone: docs/40-switch-sides.md).
static REVERSE_WINDOW: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn shows_other_side() -> bool {
    REVERSE_WINDOW.load(std::sync::atomic::Ordering::Relaxed)
}

/// In place of the password: the token of a session handed over to this viewer.
pub const HANDOVER_TOKEN: &str = "\u{1}handover:";
/// Before the password: the token of a session lost with the network
/// (`ResumeToken`), then a newline and the password; the viewer sends it as
/// `Auth.resume` with `Auth.password`.
pub const RESUME_TOKEN: &str = "\u{1}resume:";
/// Before all of that: this reconnection reopens by itself a session whose end
/// did not arrive here (a QUIC reset on the local network), with `Hello.reopen`:
/// an agent where it ended normally (the person at the PC ended it) refuses it
/// (`@agent.ended_at_computer`), the next agent after a sign-in, a sign-out or a
/// restart takes it. Never sent: only between the window and its network thread.
pub(crate) const REOPEN: &str = "\u{1}reopen\n";
/// How long after a network loss the viewer tries to get its session back (the
/// agent keeps the token as long, from when it saw the loss).
const LOST_WAIT: Duration = Duration::from_secs(120);
/// Before this long after a network loss the agent still keeps a confirmed
/// session for the token ([`LOST_WAIT`], from about when this window saw the
/// loss): its "@agent.reconnect_expired" sooner does not mean the time ran out
/// but that it has no such session any more, mostly because NuviraHub started
/// again there (killed, crashed, updated: the new agent has a new temporary
/// password and no token; LAN round 2026-12-23: refused 1 s after it came back,
/// and the window said "too much time has passed").
const TOKEN_STILL_KEPT: Duration = Duration::from_secs(100);
/// After this long without the network, the reconnection is tried every
/// [`LOST_SLOW_RETRY`] instead of every 2 s: a server lets an address ask for 10
/// connections a minute (15 at once), and 2 minutes at 2 s ran out of them, so the
/// attempts that mattered, when the network came back, were refused ("too many
/// requests"; rented Mac through a public address, 2026-12-05).
const LOST_FAST: Duration = Duration::from_secs(20);
const LOST_SLOW_RETRY: Duration = Duration::from_secs(6);
/// The pause after the server refused the request as too many from this address:
/// one request's worth of its allowance (10 a minute).
const RATE_LIMITED_RETRY: Duration = Duration::from_secs(7);

/// How long a viewer a session was handed over to keeps trying to take it.
const TAKEOVER_WAIT: Duration = Duration::from_secs(30);

/// After a remote restart: the first attempt to reconnect (the computer takes a while
/// to go down), the pause between the following ones and how long to keep trying.
const RESTART_FIRST_TRY: Duration = Duration::from_secs(20);
const RESTART_RETRY: Duration = Duration::from_secs(6);
const RESTART_WAIT: Duration = Duration::from_secs(10 * 60);
/// After a restart, until this long after it started, the attempts follow one
/// another every [`RESTART_QUICK_RETRY`] (a restart took 39-60 s on the test PCs,
/// and with a 5 s pause the window came 4-5 s after the agent was ready, LAB and
/// Lenovo 2026-12-18), then every [`RESTART_RETRY`] up to [`RESTART_WAIT`]: a
/// server lets an address ask 10 times a minute (15 at once), and the quick ones
/// use up the 15 by then. An attempt that searched the local network for its
/// whole time ([`net::LAN_FIRST_WAIT`]) is followed at once while quick, and
/// after 1 s later, so the search goes on between them and the server is asked
/// at most every 6 s.
const RESTART_QUICK: Duration = Duration::from_secs(60);
const RESTART_QUICK_RETRY: Duration = Duration::from_secs(2);
/// How long to keep asking while the session in progress there is closing
/// (`Rejoin::Closing`).
const CLOSING_WAIT: Duration = Duration::from_secs(20);

/// The first attempt after an agent that leaves for the next one (`Rejoin::SignIn`,
/// `Rejoin::Agent`): a Windows service has it ready already.
const SMOOTH_FIRST_TRY: Duration = Duration::from_millis(300);

/// After an agent that leaves for the next one ([`Rejoin::smooth`]): the pause
/// between attempts for the first [`SMOOTH_QUICK`] (the next agent registers a
/// moment after the attempt that just missed it: a request reached the server
/// 0.13 s before it and the next one came 3.5 s later, Lenovo W11 2026-12-18),
/// then up to [`SMOOTH_STEADY`], then as often as a server's allowance lets an
/// address ask for ever (10 a minute, 15 at once).
const SMOOTH_QUICK: Duration = Duration::from_secs(3);
const SMOOTH_QUICK_RETRY: Duration = Duration::from_millis(400);
const SMOOTH_STEADY: Duration = Duration::from_secs(12);
const SMOOTH_SLOW_RETRY: Duration = Duration::from_secs(6);

/// The pause of [`SMOOTH_QUICK`] and the rest after `waited`.
fn smooth_retry(waited: Duration) -> Duration {
    if waited < SMOOTH_QUICK {
        SMOOTH_QUICK_RETRY
    } else if waited < SMOOTH_STEADY {
        Duration::from_secs(1)
    } else {
        SMOOTH_SLOW_RETRY
    }
}

/// What the viewer waits for before connecting again by itself (`App::restarting`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Rejoin {
    /// The remote computer restarts (Restart, `RestartState.reconnect`).
    #[default]
    Restart,
    /// The agent at the sign-in screen ended because someone signed in
    /// ("@agent.signin_left"): the desktop's agent takes the same ID a moment later.
    SignIn,
    /// The agent of the person's session was stopped by its service
    /// ("@agent.agent_restarting"): started again, or replaced by the sign-in
    /// screen's after a sign-out.
    Agent,
    /// The session in progress there is closing ("@agent.previous_closing"): its
    /// first viewer vanished without closing, and the agent ends that session
    /// within 10 s; then this viewer gets a session of its own instead of joining
    /// the dead one (`Hello.waits_while_closing`).
    Closing,
    /// The connection was lost (nothing from the agent for 10 s, a reset): the
    /// agent keeps the session for this viewer for 2 minutes, which it reopens
    /// with its token (`ResumeToken`, `Auth.resume`) without the person at the PC
    /// being asked again.
    Lost,
}

impl Rejoin {
    /// The agent's close reason (translated, as `NetEvent::Disconnected` has it)
    /// that starts this wait.
    fn of_reason(reason: &str) -> Option<Rejoin> {
        if reason == t("agent.signin_left") {
            Some(Rejoin::SignIn)
        } else if reason == t("agent.agent_restarting") {
            Some(Rejoin::Agent)
        } else if reason == t("agent.previous_closing") {
            Some(Rejoin::Closing)
        } else {
            None
        }
    }

    /// The pause before the first attempt (a computer restarting takes a while to
    /// go down; the next agent registers within seconds), the one between the
    /// following attempts and how long to keep trying (a first sign-in can take a
    /// while to start the desktop).
    fn timing(self) -> (Duration, Duration, Duration) {
        match self {
            Rejoin::Restart => (RESTART_FIRST_TRY, RESTART_RETRY, RESTART_WAIT),
            // A Windows service starts the next agent before the one that ends
            // leaves: it is often there already.
            Rejoin::SignIn => (SMOOTH_FIRST_TRY, Duration::from_secs(1), Duration::from_secs(3 * 60)),
            Rejoin::Agent => (SMOOTH_FIRST_TRY, Duration::from_secs(1), Duration::from_secs(2 * 60)),
            // The agent refuses only while that session's viewer has been silent
            // for 3 s and ends it at 10 s: the 10 s and a margin.
            Rejoin::Closing => (Duration::from_secs(1), Duration::from_secs(1), CLOSING_WAIT),
            // The agent may not have seen the loss yet (it ends the session at 10 s
            // without packets): it says so ("@agent.previous_closing"), and the
            // viewer asks again.
            Rejoin::Lost => (Duration::from_secs(1), Duration::from_secs(2), LOST_WAIT),
        }
    }

    /// The pause before the next attempt: `first` or not (see [`Rejoin::timing`]),
    /// slower after [`LOST_FAST`] of a lost connection, and never under
    /// [`RATE_LIMITED_RETRY`] after the server said too many requests. After an
    /// attempt of `lan_round` that tried the local network first
    /// (`connect::LanTry::fast`): when it lasted the whole
    /// [`net::LAN_FIRST_WAIT`] the next one starts at once (the computer may
    /// announce itself any moment there), which asks the server no more often
    /// than 4 s of searching and the 1 s pause did before.
    fn pause_after(
        self,
        first: bool,
        waited: Duration,
        rate_limited: bool,
        lan_round: Option<Duration>,
    ) -> Duration {
        let (first_try, retry, _) = self.timing();
        let mut pause = if first { first_try } else { retry };
        if !first && self.smooth() {
            pause = smooth_retry(waited);
        }
        if !first && self.smooth() && lan_round.is_some_and(|r| r >= net::LAN_FIRST_WAIT) {
            pause = Duration::ZERO;
        }
        if !first && self == Rejoin::Restart {
            let whole_search = lan_round.is_some_and(|r| r >= net::LAN_FIRST_WAIT);
            pause = match (waited < RESTART_QUICK, whole_search) {
                (true, true) => Duration::ZERO,
                (true, false) => RESTART_QUICK_RETRY,
                (false, true) => Duration::from_secs(1),
                (false, false) => RESTART_RETRY,
            };
        }
        if self == Rejoin::Lost {
            // A session on the local network: an attempt that searched and dialed
            // there for its whole time is followed at once, after LOST_FAST 1 s
            // later (the server is then asked at most every 6 s, as with
            // LOST_SLOW_RETRY); the local network costs no server allowance.
            // After LOST_FAST the 6 s pause alone left 11 s between the dials
            // there, and the window came back 6.6 s after the network
            // (LAB 2026-12-18).
            let whole_search = !first && lan_round.is_some_and(|r| r >= net::LAN_FIRST_WAIT);
            pause = match (waited >= LOST_FAST, whole_search) {
                (false, true) => Duration::ZERO,
                (true, true) => Duration::from_secs(1),
                (false, false) => pause,
                (true, false) => pause.max(LOST_SLOW_RETRY),
            };
        }
        if rate_limited {
            pause = pause.max(RATE_LIMITED_RETRY);
        }
        pause
    }

    /// The keys of: the notice while waiting, the window's title, the notice once
    /// back, the message when it did not come back.
    fn texts(self) -> [&'static str; 4] {
        match self {
            Rejoin::Restart => {
                ["viewer.waiting_restart", "viewer.title_restarting", "viewer.restart_back", "viewer.restart_not_back"]
            }
            Rejoin::SignIn => {
                ["viewer.waiting_signin", "viewer.title_signing_in", "viewer.signin_back", "viewer.signin_not_back"]
            }
            Rejoin::Agent => {
                ["viewer.waiting_agent", "viewer.title_agent_restarting", "viewer.agent_back", "viewer.agent_not_back"]
            }
            Rejoin::Closing => {
                ["viewer.waiting_closing", "viewer.title_closing", "viewer.closing_back", "viewer.closing_not_back"]
            }
            Rejoin::Lost => ["viewer.waiting_lost", "viewer.title_lost", "viewer.lost_back", "viewer.lost_not_back"],
        }
    }

    /// The message when the window did not come back: the wait ran out
    /// (`retry`, the computer could not be reached) or the computer refused.
    /// After a network loss a refusal can come at once (the token expired, the
    /// viewer no longer allowed), and "within 2 minutes" read wrong there
    /// (LAB 2026-12-18: refused 21 s after the loss).
    ///
    /// `confirm_again`: the refusal says the person at the computer must confirm
    /// again (`@agent.reconnect_expired`). After a network loss that is the token
    /// running out; after a hand-over (restart, sign-in, the agent started again)
    /// the new agent had no token for a session the person had accepted: "could
    /// not be reached" and "too much time has passed" both read wrong there (it
    /// answered at once, linux18 round 2026-12-19).
    ///
    /// `waited`: since the loss. A token refused after a network loss well within
    /// the time the agent keeps it ([`TOKEN_STILL_KEPT`]) is not "too much time"
    /// (the agent's own words for that refusal): the computer no longer has the
    /// session.
    fn not_back_text(self, retry: bool, confirm_again: bool, waited: Duration) -> &'static str {
        match (self, retry) {
            (Rejoin::Lost, false) if confirm_again && waited < TOKEN_STILL_KEPT => "viewer.lost_not_kept",
            (Rejoin::Lost, false) => "viewer.lost_refused",
            (_, false) if confirm_again => "viewer.confirm_again",
            _ => self.texts()[3],
        }
    }

    /// The refusal `reason` after this kind of hand-over means the person at the
    /// computer must confirm the session again. On the local network the new
    /// agent says `@agent.reconnect_expired`; through the server it checks the
    /// old temporary password (it has no token to take) and says
    /// `@agent.wrong_password`, which after the agent started again means the
    /// same thing (the temporary password changes at every start; winfix2
    /// round 2026-12-19). A permanent password changed at that very moment
    /// would read the same: rare, and the text still tells what to do.
    fn needs_confirmation(self, reason: &str) -> bool {
        reason.ends_with(&t("agent.reconnect_expired"))
            || (matches!(self, Rejoin::Agent) && reason.ends_with(&t("agent.wrong_password")))
    }

    /// The computer only changes agent (someone signed in, signed out, a user
    /// switch, the agent started again): the window keeps the last picture with
    /// a note in the toolbar ([`Rejoin::smooth_texts`]) instead of the wait in
    /// the middle and a new title, as being in front of the computer.
    fn smooth(self) -> bool {
        matches!(self, Rejoin::SignIn | Rejoin::Agent)
    }

    /// The note while waiting and the one once back, for [`Rejoin::smooth`].
    fn smooth_texts(self) -> [&'static str; 2] {
        match self {
            Rejoin::SignIn => ["viewer.smooth_signin", "viewer.smooth_signin_back"],
            _ => ["viewer.smooth_agent", "viewer.smooth_agent_back"],
        }
    }

    /// For the log.
    fn after(self) -> &'static str {
        match self {
            Rejoin::Restart => "the restart",
            Rejoin::SignIn => "the sign-in",
            Rejoin::Agent => "the agent's restart",
            Rejoin::Closing => "the end of the previous session",
            Rejoin::Lost => "the network loss",
        }
    }
}

/// winit's default macOS menu bar (Hide ⌘H, Hide Others ⌥⌘H, Quit ⌘Q). Off: its
/// key equivalents are taken before the window sees the keys, so Cmd+Q quit the
/// viewer at once (no end of session, no stats) instead of quitting the remote
/// app, and Cmd+H hid the viewer. Without it they reach the remote computer like
/// Cmd+W already did (Cmd from a Mac to a Mac, Ctrl towards Windows and Linux);
/// [`menu_bar`] puts back Quit without a shortcut, and the window's close button,
/// the toolbar's End and the Dock's Quit end the viewer too.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_default_menu() -> bool {
    false
}

/// On Linux the WebViews can be children of the window only under X11 (wry), so
/// the window goes through XWayland on a Wayland desktop; GTK, which draws them,
/// is started here.
fn event_loop() -> Result<EventLoop<NetEvent>> {
    let mut builder = EventLoop::<NetEvent>::with_user_event();
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        builder.with_default_menu(macos_default_menu());
    }
    #[cfg(target_os = "linux")]
    {
        use winit::platform::x11::EventLoopBuilderExtX11;
        // WebKit's GPU path (DMA-BUF) fails without DRI3 (virtual machines, some
        // drivers): the toolbar is small and is drawn just as well by the CPU.
        // SAFETY: at startup, before the network thread exists.
        unsafe {
            std::env::set_var("GDK_BACKEND", "x11");
            if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
                std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
            }
        }
        gtk::init().context("GTK not available")?;
        builder.with_x11();
        let event_loop = builder.build()?;
        keep_gtk_x11_errors(&event_loop);
        watch_display_scale(&event_loop);
        return Ok(event_loop);
    }
    #[allow(unreachable_code)]
    Ok(builder.build()?)
}

/// Xlib has one error handler per process, and winit's takes the errors of GTK's
/// own X connection too (a WebView's window already destroyed, GLX without a
/// GPU): it would report them at its next call, and some of its calls panic on
/// an error. Errors of other connections are only logged.
#[cfg(target_os = "linux")]
fn keep_gtk_x11_errors(event_loop: &EventLoop<NetEvent>) {
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    let Some(ours) = event_loop.display_handle().ok().and_then(|h| match h.as_raw() {
        RawDisplayHandle::Xlib(xlib) => xlib.display.map(|d| d.as_ptr() as usize),
        _ => None,
    }) else {
        return;
    };
    winit::platform::x11::register_xlib_error_hook(Box::new(move |display, _event| {
        let other = display as usize != ours;
        if other {
            debug!("X11 error of GTK's connection, ignored");
        }
        other
    }));
}

/// A display scale changed during the session (Kubuntu VM, KDE Wayland, the
/// viewer through Xwayland, 2026-12-21).
///
/// winit reads the scale from Xft.dpi, but only when XSETTINGS or RandR change:
/// KDE's XSETTINGS have no Xft/DPI and change before KDE rewrites Xft.dpi in the
/// X resources, so winit read the old value each time and stayed one change
/// behind (100 % -> 200 %: no `ScaleFactorChanged`; then 200 % -> 100 %: one
/// that said 2). winit already reloads on a change of the X resources
/// (`RESOURCE_MANAGER` on the root window) but never asks for that event: it is
/// asked for here on winit's own X connection, keeping the root window's other
/// events.
///
/// GTK learns a new scale from XSETTINGS on its own connection: the session
/// window's WebViews are laid out again then (`toolbar::place`).
#[cfg(target_os = "linux")]
fn watch_display_scale(event_loop: &EventLoop<NetEvent>) {
    use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    use x11_dl::xlib;
    if let Some(display) = event_loop.display_handle().ok().and_then(|h| match h.as_raw() {
        RawDisplayHandle::Xlib(h) => h.display.map(|d| (d.as_ptr() as *mut xlib::Display, h.screen)),
        _ => None,
    }) && let Ok(x) = xlib::Xlib::open()
    {
        // SAFETY: winit's open display, on the thread that runs its event loop,
        // before the loop starts.
        unsafe {
            let (display, screen) = display;
            let root = (x.XRootWindow)(display, screen);
            let mut attrs: xlib::XWindowAttributes = std::mem::zeroed();
            if (x.XGetWindowAttributes)(display, root, &mut attrs) != 0 {
                (x.XSelectInput)(display, root, attrs.your_event_mask | xlib::PropertyChangeMask);
                (x.XFlush)(display);
            }
        }
    }
    if let Some(screen) = gtk::gdk::Screen::default() {
        let proxy = event_loop.create_proxy();
        screen.connect_monitors_changed(move |_| {
            let _ = proxy.send_event(NetEvent::Toolbar(toolbar::Action::Relayout));
        });
    }
}

/// Icon of the session windows: the N inside a screen, distinct from the app's.
#[cfg(not(target_os = "linux"))]
const ICON: &[u8] = include_bytes!("../icons/viewer-64.png");
#[cfg(any(target_os = "linux", target_os = "macos"))]
const ICON_LARGE: &[u8] = include_bytes!("../icons/viewer-256.png");

/// On macOS the session window belongs to the same bundle as the app, so the
/// Dock would show the app's icon twice: the viewer sets its own at start.
#[cfg(target_os = "macos")]
fn dock_icon() {
    use objc2::AnyThread as _;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else { return };
    let data = NSData::with_bytes(ICON_LARGE);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else { return };
    #[allow(unused_unsafe)]
    unsafe {
        NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
    }
}

/// The viewer's own menu bar on macOS: the app menu with Quit and no shortcut, in
/// place of winit's default one ([`macos_default_menu`]), so that Cmd+Q and Cmd+H
/// reach the remote computer. With no menu at all the menu bar kept showing the
/// menus of the program that was in front before.
#[cfg(target_os = "macos")]
fn menu_bar() {
    use objc2::{MainThreadMarker, MainThreadOnly as _, sel};
    use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
    use objc2_foundation::{NSString, ns_string};

    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    if app.mainMenu().is_some() {
        return;
    }
    let quit_title = NSString::from_str(&nuvira_i18n::tf("tray.quit", &[("name", "NuviraHub")]));
    // SAFETY: AppKit objects made and used on the main thread; `terminate:` is
    // NSApplication's own action, sent up the responder chain to it.
    unsafe {
        let quit = NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &quit_title,
            Some(sel!(terminate:)),
            ns_string!(""),
        );
        let app_menu = NSMenu::new(mtm);
        app_menu.addItem(&quit);
        let app_item = NSMenuItem::new(mtm);
        app_item.setSubmenu(Some(&app_menu));
        let bar = NSMenu::new(mtm);
        bar.addItem(&app_item);
        app.setMainMenu(Some(&bar));
    }
}

/// Switch sides on macOS: the window with the technician's screen is started by the
/// agent, a background process that is never the active program, and since macOS 14
/// a program cannot make itself active (cooperative activation): the window opened
/// behind the front program's windows (seen on a Mac mini with macOS 27.2.1 behind
/// a Finder window). Ordered in front of the other programs' windows without
/// activating anything, as on Windows, where it opens on top; the keyboard focus
/// stays where it was.
#[cfg(target_os = "macos")]
pub(crate) fn order_front_regardless(window: &winit::window::Window) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = window.window_handle() else { return };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else { return };
    // SAFETY: winit's NSView of a live window, used on the main thread (the event
    // loop's), where this is called.
    let view: &objc2_app_kit::NSView = unsafe { appkit.ns_view.cast().as_ref() };
    if let Some(ns_window) = view.window() {
        ns_window.orderFrontRegardless();
        info!("switch sides: window put in front");
    }
}

fn icon(png_bytes: &[u8]) -> Option<winit::window::Icon> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png_bytes)).read_info().ok()?;
    let mut rgba = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut rgba).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    rgba.truncate(info.buffer_size());
    winit::window::Icon::from_rgba(rgba, info.width, info.height).ok()
}

/// Attributes shared by the viewer's windows (session, file manager): their own
/// icon and, on Linux, their own window class, so that the desktop does not take
/// them for the app's windows.
fn window_attributes() -> winit::window::WindowAttributes {
    let attrs = Window::default_attributes();
    #[cfg(windows)]
    let attrs = {
        use winit::platform::windows::WindowAttributesExtWindows;
        attrs.with_window_icon(icon(ICON)).with_taskbar_icon(icon(ICON))
    };
    #[cfg(target_os = "linux")]
    let attrs = {
        use winit::platform::x11::WindowAttributesExtX11;
        attrs.with_window_icon(icon(ICON_LARGE)).with_name("nuvira-viewer", "nuvira-viewer")
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let attrs = attrs.with_window_icon(icon(ICON));
    attrs
}

/// On Windows the session windows form their own group in the taskbar, with their
/// icon, instead of joining the app's (same program).
#[cfg(windows)]
fn own_taskbar_group() {
    // SAFETY: a static wide string; called once at start-up.
    let result = unsafe {
        windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(windows::core::w!(
            "NuviraHub.Viewer"
        ))
    };
    if let Err(e) = result {
        debug!("taskbar group not set: {e}");
    }
}

/// Where the session window saves recordings unless told otherwise.
pub fn default_recording_dir() -> PathBuf {
    recorder::default_dir()
}

/// Recording of the session (see `recorder.rs`).
struct Recording {
    /// Read by the decoding thread, which writes the files.
    switch: Arc<recorder::Switch>,
    dir: PathBuf,
    /// The person at the remote computer allows it.
    available: bool,
    /// On at the agent (as it last said): the person there was told.
    on: bool,
    /// `--record`: to start as soon as connected.
    at_start: bool,
    /// Asked to the agent, no answer yet.
    asked: bool,
    /// The server's rules want every session recorded.
    required: bool,
}

/// Locking the remote computer when the session ends (`SetLockOnEnd`).
#[derive(Default)]
struct LockOnEnd {
    /// The agent can.
    available: bool,
    /// Asked for (`--lock-on-end`, the toolbar): asked again after a reconnection.
    wanted: bool,
    /// What the agent says: it will lock, and its setting or the rules want it.
    on: bool,
    forced: bool,
}

struct App {
    /// Keeps a copy of the last frame for `--snapshot`.
    keep_last_frame: bool,
    last_frame: Option<nuvira_codec::YuvFrame>,
    /// The picture on screen now, for a screenshot (the toolbar's button).
    shown: Option<nuvira_codec::YuvFrame>,
    /// A screenshot is being written (one at a time).
    saving_screenshot: bool,
    /// `--screenshot-after`.
    screenshot_after: Option<u64>,
    /// Tests: this many seconds after connecting, sends a few drawings.
    draw_after: Option<u64>,
    /// `--actions`: toolbar actions sent this many seconds after connecting.
    timed_actions: Vec<(u64, toolbar::Action)>,
    /// The agent shows drawings (A8), and the pen's state.
    annotations_offered: bool,
    drawing: drawing::Drawing,
    /// A press of the left button, for files dragged out of the window (A15 b).
    drag_out: drag_out::DragOut,
    /// Locking the remote computer at the end of the session.
    lock: LockOnEnd,
    /// `--hide-wallpaper`: asked again at every connection.
    hide_wallpaper: bool,
    /// The agent can restart into safe mode with networking.
    restart_safe_mode: bool,
    /// The technician's microphone: (offered, played there now).
    microphone: (bool, bool),
    /// `--microphone`.
    microphone_at_start: bool,
    /// The agent warned that the session ends without activity: the next local
    /// mouse or key event answers (`Activity`).
    idle_warned: bool,
    /// X11: the second event of a wheel notch made of a button press and release.
    #[cfg(target_os = "linux")]
    button_wheel: wheel_x11::ButtonWheel,
    slot: Arc<FrameSlot>,
    /// Statistics log of the current session (`NUVIRA_STATS`), only when it is on.
    session_stats: Option<Arc<session_stats::ViewerStats>>,
    started: Instant,
    report: Report,
    /// Agent to connect to as soon as the window is ready.
    connect: Option<(net::Target, Option<String>)>,
    proxy: EventLoopProxy<NetEvent>,
    input: Option<UnboundedSender<InputEvent>>,
    net_thread: Option<std::thread::JoinHandle<()>>,
    /// Control messages towards the agent (feedback, screen, quality, chat).
    control: Option<UnboundedSender<nuvira_proto::v1::control_message::Msg>>,
    /// Drawing area last told to the agent (it encodes the image at that size).
    sent_view_size: Option<(u32, u32)>,
    /// Files to send to the agent.
    files: Option<UnboundedSender<net::Outgoing>>,
    /// File manager window and transfers.
    fm: filemanager::FileManager,
    /// `--download`/`--upload`: transfers to start once connected, and resume.
    cli_transfers: (Vec<String>, PathBuf, Vec<PathBuf>, String, bool),
    cli_started: bool,
    /// `--send-file`: to send as soon as connected.
    pending_files: Vec<PathBuf>,
    /// Feedback for the adaptive bitrate: window start, total latencies and network
    /// latencies (ms) of the frames shown since then.
    feedback_window: (Instant, Vec<u32>, Vec<u32>),
    view_only: bool,
    /// Keyboard and mouse not allowed in this session (limits, or switched off by the
    /// person at the remote computer): nothing is sent, whatever view_only says.
    input_blocked: bool,
    /// What the person at the remote computer switched off, as the agent last said.
    switched_off: Vec<String>,
    /// Who joined this session (shared sessions), as the agent last said.
    guests: Vec<String>,
    /// The guests' numbers in the session and whether each can take it over.
    guest_ids: Vec<u64>,
    guest_can_take_over: Vec<bool>,
    /// The session was handed over to this viewer (since then): it connects again.
    taking_over: Option<Instant>,
    /// This viewer handed the session over (to whom): it ends.
    handed_to: Option<String>,
    /// The remote pointer drawn here (Hello.cursor): its shape, as this
    /// computer's pointer too, and position; the remote screen's size; where this
    /// mouse last pointed in the picture (0..1).
    pointer: Pointer,
    /// Privacy mode on at the agent (as it last said).
    privacy: bool,
    /// The remote computer's sound: None when this session has none, else on or muted.
    sound: Option<bool>,
    /// `--privacy`: to turn on as soon as connected.
    privacy_at_start: bool,
    /// The remote resolution adapted to the window.
    adapt: Adapt,
    recording: Recording,
    /// `--restart`: to ask as soon as connected.
    /// `--safe-mode` with `--restart`.
    restart_safe_mode_at_start: bool,
    restart_at_start: bool,
    restart_check_at_start: bool,
    /// The agent tells who else is signed in (Hello.restart_users).
    restart_users: bool,
    /// RestartCheck sent: its answer opens the confirmation.
    restart_check_pending: bool,
    /// Continuing as administrator (docs/58).
    elevate: Elevate,
    /// `--terminal` or `--no-screen`: no session window, only terminals (or the
    /// Tools window, its terminals and its file manager).
    terminal_only: bool,
    /// `--no-screen`: the Tools window, when the agent has the system tools.
    no_screen: bool,
    /// The Tools window: processes, services, logs.
    tools: tools::Tools,
    /// Towards the network for the Tools window.
    sys_link: Option<UnboundedSender<net::SysCmd>>,
    /// The remote camera's window (S5).
    camera: camera::Camera,
    /// Towards the network for the camera window.
    cam_link: Option<UnboundedSender<net::CamCmd>>,
    /// Saved credentials (S6): their window and the API connection for them.
    credentials: credentials::Credentials,
    /// The agent has the system tools (Hello), and the session allows them now (Permissions).
    system_tools: (bool, bool),
    /// The agent answers the file manager (Hello; in a session without the screen
    /// only with the tools).
    fm_offered: bool,
    terminals: terminal::Terminals,
    tunnels: tunnels::Tunnels,
    /// Towards the network for the tunnels.
    tunnel_link: Option<UnboundedSender<net::TunnelCmd>>,
    /// Documents printed on the remote computer, and the print window.
    printing: printing::Printing,
    /// Towards the network for the terminals, once connected to an agent that has them.
    term_link: Option<UnboundedSender<net::TermCmd>>,
    /// `--terminal-type`: still to type in the first terminal.
    terminal_type: Option<Vec<u8>>,
    /// `--input-test`: moves sent so far.
    input_test: Option<u32>,
    /// `--type-keys`: clock measurements seen so far (one a second) and the text.
    type_keys: Option<(u32, String)>,
    /// `--click-at`.
    click_at: Option<(f32, f32)>,
    /// `--handover-after`: the wait, and when the session started.
    handover_after: Option<(Duration, Option<Instant>)>,
    /// This window shows the screen of this technician (switch sides).
    reverse_of: Option<String>,
    /// The agent can open a window with this computer's screen (switch sides).
    switch_offered: bool,
    /// This computer's screen is shown there now.
    switching: bool,
    /// `--switch-after`, `--switch-back-after`.
    switch_test: Option<SwitchTest>,
    /// `--terminal-log`.
    terminal_log: Option<std::fs::File>,
    /// Fit or real size, and the pan at real size.
    view: render::View,
    /// The window at the remote screen's real size until the person resizes it.
    auto_size: autosize::AutoSize,
    /// The session window's size when it opens, in points (`--window-size` for tests).
    window_size: (f64, f64),
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    toolbar: Option<toolbar::Toolbar>,
    chat: Option<toolbar::ChatPanel>,
    menu: Option<toolbar::Menu>,
    /// Message in the middle of the window until the first image.
    notice: Option<toolbar::Notice>,
    /// Where the two-factor code goes, while the message in the middle asks for it.
    code_reply: Option<tokio::sync::oneshot::Sender<Option<String>>>,
    quality: nuvira_proto::v1::Quality,
    /// The remote computer's name: the ID or alias typed until the agent says its
    /// own name (then `agent_named`). File names and reports use it.
    agent: String,
    agent_named: bool,
    /// Its name in the address book ("" none, `--book-name`).
    book_name: String,
    stats: Stats,
    /// Agent clock minus ours (from the measurement with the lowest RTT).
    clock_offset_us: Option<i64>,
    best_rtt_us: u64,
    rtt_us: u64,
    pressed_keys: HashSet<String>,
    /// The controlled computer is a Mac (see [`w3c_code`](keys::w3c_code)).
    remote_mac: bool,
    /// The controlled computer runs Windows: AltGr needs no [`AltGrFix`] there.
    remote_windows: bool,
    /// The controlled device is a phone that takes characters (see
    /// [`App::typed_as_text`](window_events)).
    remote_phone: bool,
    /// Keys whose press went to the phone as text: their release is not sent.
    typed_keys: HashSet<String>,
    /// The agent can do Ctrl+Alt+Del (a Windows agent started by NuviraHub's service).
    secure_attention: bool,
    /// Windows towards a Mac or Linux: when the left Ctrl went down, and whether it was
    /// the one Windows adds to AltGr (see [`AltGrFix`]).
    altgr: AltGrFix,
    /// Windows: the hook that takes the Windows key for the session ([`win_keys`]).
    #[cfg(windows)]
    win_keys: Option<win_keys::WinKeyHook>,
    exit_reason: Option<String>,
    /// Why the session ended, for the user (translated); printed as `@closed` for the app.
    closed_message: Option<String>,
    /// `--error-dialog`: that reason in a dialog before closing.
    error_dialog: bool,
    /// The dialog is open: the viewer closes when it is answered.
    closing: bool,
    /// The remote computer is restarting since then: the viewer waits and reconnects.
    restarting: Option<Instant>,
    /// It restarted, but the viewer cannot connect again by itself (no permanent password).
    restarted: bool,
    /// What the wait in `restarting` is for.
    rejoin: Rejoin,
    /// The agent's token for reopening this session after a network loss
    /// (`ResumeToken`); never logged.
    resume_token: Option<String>,
    /// Reconnecting after a loss with this token (`Rejoin::Lost`).
    resuming: Option<String>,
    /// Reconnecting after a reset on the local network ([`REOPEN`]).
    reopening: bool,
    /// When the last attempt to connect started (`start_session`).
    attempt_started: Option<Instant>,
}

impl App {
    fn send(&self, event: Event) {
        if let (false, false, Some(input)) = (self.view_only, self.input_blocked, &self.input) {
            let _ = input.send(InputEvent { event: Some(event) });
        }
    }

    /// Every 250 ms sends the agent the median and minimum latency of the frames shown.
    /// Called for every frame and for every clock measurement (once a second), so that
    /// on a still screen the last frames do not wait for the next one to be reported.
    fn send_feedback(&mut self) {
        let (since, latencies, transits) = &mut self.feedback_window;
        let window = since.elapsed();
        if window < Duration::from_millis(250) || latencies.is_empty() {
            return;
        }
        latencies.sort_unstable();
        transits.sort_unstable();
        let feedback = nuvira_proto::v1::Feedback {
            latency_ms_p50: latencies[latencies.len() / 2],
            latency_ms_min: latencies[0],
            frames: latencies.len() as u32,
            window_ms: window.as_millis() as u32,
            transit_ms_p50: transits.get(transits.len() / 2).copied(),
            transit_ms_min: transits.first().copied(),
            // Losses of the video as datagrams: added by the network side.
            ..Default::default()
        };
        latencies.clear();
        transits.clear();
        *since = Instant::now();
        self.send_control(nuvira_proto::v1::control_message::Msg::Feedback(feedback));
    }

    fn send_control(&self, msg: nuvira_proto::v1::control_message::Msg) {
        if let Some(tx) = &self.control {
            let _ = tx.send(msg);
        }
    }

    /// Tells the agent the pixels of the window, so that it encodes no more than are
    /// drawn; real size wants the screen's own resolution (0x0).
    fn send_view_size(&mut self) {
        let Some(window) = &self.window else { return };
        // While recording the agent sends the full screen (the window shows it reduced):
        // readable text in the video, and resizing the window does not cut the file.
        let size = if self.view.actual || self.recording.on || self.recording.asked {
            (0, 0)
        } else {
            let s = window.inner_size();
            view_size_to_ask((s.width, s.height), self.pointer.screen)
        };
        if size.0 > 0 && size.1 == 0 || self.sent_view_size == Some(size) {
            return;
        }
        self.sent_view_size = Some(size);
        self.send_control(nuvira_proto::v1::control_message::Msg::ViewSize(nuvira_proto::v1::ViewSize {
            width: size.0,
            height: size.1,
        }));
    }

    /// The size to ask the agent for: the window's when adapting, 0x0 (its own)
    /// otherwise; `None` while the window has no size (minimised).
    fn adapt_target(&self) -> Option<(u32, u32)> {
        let a = &self.adapt;
        if !(a.wanted && a.allowed && a.display != ALL_DISPLAYS) {
            return Some((0, 0));
        }
        let s = self.window.as_ref()?.inner_size();
        (s.width > 0 && s.height > 0).then_some((s.width, s.height))
    }

    /// Asks the agent for the remote resolution, if it changed since the last request.
    fn send_adapt(&mut self) {
        if !self.adapt.available {
            return;
        }
        let Some(target) = self.adapt_target() else { return };
        // Nothing to put back if the session never changed it.
        let unchanged = self.adapt.sent == Some(target) || (target == (0, 0) && self.adapt.sent.is_none());
        if unchanged {
            self.adapt.asked_by_click = false;
            return;
        }
        info!("remote resolution for a {}x{} area asked", target.0, target.1);
        self.adapt.sent = Some(target);
        self.adapt.waiting = true;
        self.send_control(nuvira_proto::v1::control_message::Msg::SetResolution(nuvira_proto::v1::SetResolution {
            width: target.0,
            height: target.1,
        }));
    }

    /// The request leaves once the window has stopped changing size (while it is
    /// dragged, the remote screen would change at every step).
    fn schedule_adapt(&mut self) {
        if !self.adapt.wanted || !self.adapt.available {
            return;
        }
        self.adapt.generation += 1;
        let (generation, proxy) = (self.adapt.generation, self.proxy.clone());
        std::thread::spawn(move || {
            std::thread::sleep(ADAPT_SETTLE);
            let _ = proxy.send_event(NetEvent::AdaptSettled(generation));
        });
    }

    /// Connects to the agent (again, after a restart) with the window already open.
    fn start_session(&mut self) {
        let Some((target, password)) = self.connect.clone() else { return };
        // After a network loss: the token, then the password.
        let password = match &self.resuming {
            Some(token) => Some(format!("{RESUME_TOKEN}{token}\n{}", password.unwrap_or_default())),
            None => password,
        };
        let password = match self.reopening {
            true => Some(format!("{REOPEN}{}", password.unwrap_or_default())),
            false => password,
        };
        self.attempt_started = Some(Instant::now());
        let session = net::start(
            target,
            password,
            self.proxy.clone(),
            self.slot.clone(),
            self.recording.switch.clone(),
            (false, false),
        );
        self.input = Some(session.input);
        self.control = Some(session.control.clone());
        self.term_link = Some(session.terminals);
        self.tunnel_link = Some(session.tunnels);
        self.sys_link = Some(session.systools);
        self.cam_link = Some(session.camera);
        self.fm.connect(filemanager::Link {
            control: session.control,
            files: session.files.clone(),
            downloads: session.downloads.clone(),
        });
        self.files = Some(session.files);
        self.net_thread = session.thread;
    }

    /// Restart button: an agent that can tell is asked first who else is signed in,
    /// and its answer opens the confirmation (an older agent: the confirmation at once).
    fn ask_restart(&mut self) {
        if self.restart_users {
            self.restart_check_pending = true;
            self.send_control(nuvira_proto::v1::control_message::Msg::RestartCheck(nuvira_proto::v1::RestartCheck {}));
        } else {
            self.confirm_restart(&[]);
        }
    }

    /// The confirmation, with the other people signed in whose sessions a restart closes.
    fn confirm_restart(&self, others: &[String]) {
        let mut text = tf("viewer.restart_confirm", &[("agent", &self.shown())]);
        if !others.is_empty() {
            text += "\n\n";
            text += &tf("viewer.restart_others", &[("users", &others.join(", "))]);
        }
        // The dialog blocks its own thread, not the session.
        let proxy = self.proxy.clone();
        let safe_mode = self.restart_safe_mode;
        let parent = self.window.as_deref().and_then(msgbox::parent_of);
        std::thread::spawn(move || {
            let (normal, safe) = (t("viewer.restart_normal"), t("viewer.restart_safe_mode"));
            let cancel = t("viewer.cancel");
            let buttons = match safe_mode {
                true => rfd::MessageButtons::YesNoCancelCustom(normal.clone(), safe.clone(), cancel),
                false => rfd::MessageButtons::YesNo,
            };
            // A box that could not be shown answers Cancel: no restart.
            let answer =
                msgbox::show(parent, rfd::MessageLevel::Warning, t("viewer.restart_title"), text, buttons);
            let action = match answer {
                rfd::MessageDialogResult::Yes => Some(toolbar::Action::RestartConfirmed),
                rfd::MessageDialogResult::Custom(c) if c == normal => Some(toolbar::Action::RestartConfirmed),
                rfd::MessageDialogResult::No if safe_mode => Some(toolbar::Action::RestartSafeModeConfirmed),
                rfd::MessageDialogResult::Custom(c) if c == safe => {
                    Some(toolbar::Action::RestartSafeModeConfirmed)
                }
                _ => None,
            };
            if let Some(action) = action {
                let _ = proxy.send_event(NetEvent::Toolbar(action));
            }
        });
    }

    /// The restart was asked for and is not done: a box says why, since the
    /// toolbar's notice is cut and goes away after a few seconds.
    fn restart_refused(&self, text: String) {
        self.notice(&text, false);
        let parent = self.window.as_deref().and_then(msgbox::parent_of);
        // The dialog blocks its own thread, not the session.
        std::thread::spawn(move || {
            let title = t("viewer.restart_title");
            let _ = msgbox::show(parent, rfd::MessageLevel::Warning, title, text, rfd::MessageButtons::Ok);
        });
    }

    /// The session is over and the viewer closes, with message as its reason (for
    /// the app's Connect page, `@closed`). With `--error-dialog` the message is
    /// shown first in a dialog (information when the person at the remote
    /// computer ended it, a warning otherwise) and the window closes when it is
    /// answered: the technician sees why, not only a window that goes away.
    fn close_saying(&mut self, event_loop: &ActiveEventLoop, message: String, information: bool) {
        self.closed_message = Some(message.clone());
        if !self.error_dialog {
            event_loop.exit();
            return;
        }
        if self.closing {
            return;
        }
        self.closing = true;
        // The dialog blocks its own thread, not the window (as the restart's).
        let proxy = self.proxy.clone();
        let title = tf("viewer.closed_title", &[("agent", &self.shown())]);
        let parent = self.window.as_deref().and_then(msgbox::parent_of);
        std::thread::spawn(move || {
            let level = if information { rfd::MessageLevel::Info } else { rfd::MessageLevel::Warning };
            let _ = msgbox::show(parent, level, title, message, rfd::MessageButtons::Ok);
            let _ = proxy.send_event(NetEvent::ClosedDialogAnswered);
        });
    }

    /// The session ended while the remote computer restarts: the window stays open
    /// with a message, and a new attempt starts after a pause.
    /// Switch sides ended (taken back, closed there, or failed): the window back.
    fn switch_ended(&mut self, text: &str) {
        self.switching = false;
        if let Some(toolbar) = &self.toolbar {
            toolbar.update("{switching:false}");
        }
        if let Some(window) = &self.window {
            window.set_minimized(false);
            window.focus_window();
        }
        self.notice(text, false);
    }

    /// Windows of a session without the screen still open (Tools, terminals, file manager).
    fn no_screen_windows(&self) -> bool {
        !self.terminals.is_empty() || self.tools.is_open() || self.fm.is_open()
    }

    /// A new terminal window (toolbar, Tools window).
    fn open_terminal(&mut self, event_loop: &ActiveEventLoop) {
        let title = tf("term.title", &[("agent", &self.shown())]);
        if let Err(e) = self.terminals.open(event_loop, self.proxy.clone(), &title, "") {
            error!("terminal not available: {e:#}");
        }
    }

    /// The file manager (toolbar, Tools window), above the session window if any.
    fn open_file_manager(&mut self, event_loop: &ActiveEventLoop) {
        let shown = self.shown();
        let title = if shown.is_empty() { t("fm.title") } else { tf("fm.title_agent", &[("agent", &shown)]) };
        if let Err(e) = self.fm.open(event_loop, self.proxy.clone(), self.window.as_deref(), &title) {
            error!("file manager not available: {e:#}");
        }
    }

    /// The session's links are dropped (it ended), before connecting again.
    fn drop_session(&mut self) {
        self.release_keys();
        self.input = None;
        self.control = None;
        self.files = None;
        self.term_link = None;
        self.tunnel_link = None;
        self.sys_link = None;
        self.tools.disconnect();
        self.cam_link = None;
        self.camera.disconnect();
        self.credentials.disconnect();
        self.net_thread = None;
    }

    /// Connects again after `pause` (NetEvent::Reconnect).
    fn reconnect_after(&self, pause: Duration) {
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(pause);
            let _ = proxy.send_event(NetEvent::Reconnect);
        });
    }

    /// The handover menu: the guests that can take the session over.
    fn handover_items(&self) -> Vec<(String, String)> {
        self.guests
            .iter()
            .zip(&self.guest_ids)
            .zip(&self.guest_can_take_over)
            .filter(|(_, can)| **can)
            .map(|((name, id), _)| (format!("handover:{id}"), name.clone()))
            .collect()
    }

    /// Asks before handing the session over to guest `id`.
    fn confirm_handover(&self, id: u64) {
        let Some(name) = self.guest_ids.iter().position(|g| *g == id).and_then(|i| self.guests.get(i)).cloned() else {
            return;
        };
        let text = tf("viewer.handover_confirm", &[("name", &name)]);
        let proxy = self.proxy.clone();
        let parent = self.window.as_deref().and_then(msgbox::parent_of);
        std::thread::spawn(move || {
            let answer = msgbox::show(
                parent,
                rfd::MessageLevel::Info,
                t("viewer.handover_title"),
                text,
                rfd::MessageButtons::OkCancel,
            );
            if answer == rfd::MessageDialogResult::Ok {
                let _ = proxy.send_event(NetEvent::Toolbar(toolbar::Action::HandOverConfirmed(id)));
            }
        });
    }

    /// The message in the middle of the window (until the first picture).
    fn show_notice(&mut self, text: String) {
        match (&self.notice, &self.window) {
            (Some(notice), _) => notice.set_text(&text),
            (None, Some(window)) => match toolbar::Notice::new(window.clone(), self.proxy.clone(), &text) {
                Ok(notice) => {
                    self.notice = Some(notice);
                    // Made over an open menu: hidden until the menu closes.
                    self.notice_under_menu();
                }
                Err(e) => debug!("notice not available: {e:#}"),
            },
            _ => {}
        }
    }

    fn wait_for_restart(&mut self, reason: &str, pause: Duration) {
        let [notice, title, ..] = self.rejoin.texts();
        info!(
            "waiting to connect again after {} ({reason}); trying again in {} ms",
            self.rejoin.after(),
            pause.as_millis()
        );
        self.drop_session();
        if let Some((target, _)) = &self.connect {
            target.rejoining(self.restarting);
        }
        if self.rejoin.smooth() {
            self.notice(&tf(self.rejoin.smooth_texts()[0], &[("agent", &self.shown())]), true);
            if let Some(toolbar) = &self.toolbar {
                toolbar.update("{restart:false}");
            }
            self.reconnect_after(pause);
            return;
        }
        self.show_notice(tf(notice, &[("agent", &self.shown())]));
        if let Some(window) = &self.window {
            window.set_title(&tf(title, &[("agent", &self.shown())]));
        }
        if let Some(toolbar) = &self.toolbar {
            toolbar.update("{restart:false}");
        }
        self.reconnect_after(pause);
    }

    fn ctrl_alt_held(&self) -> bool {
        keys::sas_modifiers_held(&self.pressed_keys, keys::mac_swapped(self.remote_mac))
    }

    /// Windows: the hook gives the Windows key to this window's session only while
    /// keys are sent (not while only watching or refused by the remote computer).
    #[cfg(windows)]
    fn sync_win_keys(&self) {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let sending = self.win_keys.is_some() && self.input.is_some() && !self.view_only && !self.input_blocked;
        let window = self.window.as_ref().filter(|_| sending).and_then(|w| match w.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        });
        win_keys::set_target(window);
    }

    /// `--download`/`--upload`: the viewer exits once nothing is running any more.
    fn cli_transfers_over(&mut self, event_loop: &ActiveEventLoop) {
        if self.cli_started && self.fm.idle() {
            let failed = self.fm.failed();
            info!(failed, "transfers over");
            self.exit_reason =
                Some(if failed == 0 { "transfers over".into() } else { format!("transfers over, {failed} failed") });
            event_loop.exit();
        }
    }

    fn release_keys(&mut self) {
        for code in std::mem::take(&mut self.pressed_keys) {
            self.send(Event::Key(Key { code, down: false }));
        }
    }

    /// The remote computer as the windows show it (docs/17-address-book.md):
    /// its address book name and its own name, "PC-MARINO — DESKTOP-1".
    fn shown(&self) -> String {
        shown_name(&self.book_name, self.agent_named.then_some(self.agent.as_str()), &self.agent)
    }

    fn update_title(&self) {
        let Some(window) = &self.window else { return };
        // Switch sides: the window says whose screen it is, not the statistics.
        if let Some(name) = &self.reverse_of {
            window.set_title(&tf("viewer.reverse_title", &[("name", name)]));
            return;
        }
        let s = &self.stats;
        let latency = if self.clock_offset_us.is_some() && s.frames > 0 {
            format!("{:.0} ms", s.latency_us as f64 / s.frames as f64 / 1000.0)
        } else {
            "…".into()
        };
        let title = tf(
            "viewer.title",
            &[
                ("agent", &self.shown()),
                ("fps", &format!("{:.0}", s.fps())),
                ("latency", &latency),
                ("rtt", &format!("{:.1}", self.rtt_us as f64 / 1000.0)),
                ("mbps", &format!("{:.1}", s.mbps())),
                ("enc", &format!("{:.1}", s.encode_us as f64 / s.frames.max(1) as f64 / 1000.0)),
                ("dec", &format!("{:.1}", s.decode_us as f64 / s.frames.max(1) as f64 / 1000.0)),
            ],
        );
        debug!("{title}");
        window.set_title(&title);
        if let Some(toolbar) = &self.toolbar {
            let stats = format!("{:.0} fps · {latency}", s.fps());
            toolbar.update(&format!("{{stats:{}}}", toolbar::js_string(&stats)));
        }
    }

    fn send_file(&self, path: PathBuf) {
        if let Some(files) = &self.files {
            info!("file to send: {}", path.display());
            let _ = files.send(net::Outgoing::File(path));
        }
    }

    /// Answers the agent's idle warning.
    fn still_here(&mut self) {
        self.idle_warned = false;
        info!("activity after the idle warning");
        self.send_control(nuvira_proto::v1::control_message::Msg::Activity(nuvira_proto::v1::Activity {}));
        self.notice(&t("viewer.idle_over"), false);
    }

    /// Saves the picture on screen as PNG in Pictures/NuviraHub, with the remote
    /// pointer drawn where it is, on a thread of its own (a 4K picture takes a
    /// moment to convert and compress).
    fn screenshot(&mut self) {
        if self.saving_screenshot {
            return;
        }
        let Some(frame) = &self.shown else {
            self.notice(&t("viewer.screenshot_none"), false);
            return;
        };
        let frame = frame.clone();
        let cursor = self.pointer_overlay();
        let dir = recorder::pictures_dir();
        let stem = recorder::file_stem(&self.agent);
        let proxy = self.proxy.clone();
        self.saving_screenshot = true;
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<PathBuf> {
                std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
                let path = (1..)
                    .map(|n| match n {
                        1 => dir.join(format!("{stem}.png")),
                        n => dir.join(format!("{stem} ({n}).png")),
                    })
                    .find(|p| !p.exists())
                    .expect("a free name");
                let planes = frame.with_planes();
                cpu::write_screenshot(&planes, cursor.as_ref(), &path)
                    .with_context(|| path.display().to_string())?;
                Ok(path)
            })();
            let _ = proxy.send_event(NetEvent::ScreenshotSaved(result.map_err(|e| format!("{e:#}"))));
        });
    }

    /// The remote pointer as it is now, wherever it is (for a screenshot).
    fn pointer_overlay(&self) -> Option<render::CursorOverlay> {
        let p = &self.pointer;
        let (x, y, visible, serial) = p.position?;
        let s = p.shape.as_ref().filter(|s| s.serial == serial && visible)?;
        let (sw, sh) = (p.screen.0.max(1) as f32, p.screen.1.max(1) as f32);
        Some(cursor_overlay(s, x, y, sw, sh))
    }

    /// The graphics card was lost: drawn with another renderer from now on, the last
    /// picture first.
    fn recover_renderer(&mut self) {
        let Some(r) = self.renderer.as_mut() else { return };
        let Some(info) = r.recover() else { return };
        if let Some(yuv) = &self.shown {
            r.upload(yuv);
            r.render();
        }
        self.report.renderer = Some(info);
    }

    /// The remote pointer: this computer's pointer takes its shape while this
    /// viewer controls; it is drawn into the picture where the remote computer moves
    /// it (its own mouse, a program) or while only watching. Hidden by the agent
    /// (drawn in the picture again, a recording): the usual pointer.
    fn update_pointer(&mut self) {
        let p = &self.pointer;
        let (Some(window), Some(r)) = (&self.window, self.renderer.as_mut()) else { return };
        let Some((x, y, visible, serial)) = p.position else { return };
        let shape = p.shape.as_ref().filter(|s| s.serial == serial && visible);
        let (sw, sh) = (p.screen.0.max(1) as f32, p.screen.1.max(1) as f32);
        let controlling = !self.view_only && !self.input_blocked;
        match (shape, &p.os) {
            (Some(_), Some(os)) if controlling => window.set_cursor(os.clone()),
            _ => window.set_cursor(winit::window::CursorIcon::Default),
        }
        // Drawn unless it is where this mouse put it (within 3 pixels).
        let here = p.local.is_some_and(|(lx, ly)| (lx * sw - x as f32).abs() <= 3.0 && (ly * sh - y as f32).abs() <= 3.0);
        let overlay = shape.filter(|_| !(controlling && here)).map(|s| cursor_overlay(s, x, y, sw, sh));
        if r.set_cursor(overlay) {
            window.request_redraw();
        }
    }

    fn notice(&self, text: &str, sticky: bool) {
        if let Some(toolbar) = &self.toolbar {
            toolbar.update(&format!("{{notice:{},sticky:{sticky}}}", toolbar::js_string(text)));
        }
    }

    /// The menu's entry: there while it can be asked, off while the answer is awaited.
    fn show_elevate(&self) {
        if let Some(toolbar) = &self.toolbar {
            let offered = self.elevate.offered && !self.input_blocked;
            toolbar.update(&format!("{{elevate:{offered},elevatePending:{}}}", self.elevate.pending));
        }
    }

    fn show_chat(&mut self, open: bool) {
        if let Some(chat) = self.chat.as_mut() {
            chat.set_visible(open);
        }
        if let Some(toolbar) = &self.toolbar {
            toolbar.update(&format!("{{chat:{open}}}"));
        }
    }

    fn update_toolbar_state(&self) {
        let (Some(toolbar), Some(window)) = (&self.toolbar, &self.window) else { return };
        toolbar.update(&format!(
            "{{viewOnly:{},inputBlocked:{},privacy:{},recording:{},recordingRequired:{},actualSize:{},fullscreen:{},quality:{},resolutionAvailable:{},adaptResolution:{},sound:{}}}",
            self.view_only || self.input_blocked,
            self.input_blocked,
            self.privacy,
            self.recording.on,
            self.recording.required,
            self.view.actual,
            window.fullscreen().is_some(),
            toolbar::js_string(toolbar::quality_name(self.quality)),
            self.adapt.available && self.adapt.allowed,
            self.adapt.wanted,
            self.sound.unwrap_or(false)
        ));
    }
}

/// Automated tests of switching sides: when to switch and when to take control back.
struct SwitchTest {
    after: Duration,
    back_after: Option<Duration>,
    /// When the session started, then when it switched.
    since: Option<Instant>,
}

/// "All the screens" in SelectDisplay and Displays.
const ALL_DISPLAYS: u32 = 65535;
/// How long the window must keep its size before the remote resolution follows it.
const ADAPT_SETTLE: Duration = Duration::from_millis(800);

/// Continuing as administrator (docs/58): the menu's entry.
#[derive(Default)]
struct Elevate {
    /// The agent can be asked (`Hello.can_elevate`).
    offered: bool,
    /// Asked: until the agent says no, or the session comes back.
    pending: bool,
}

impl Elevate {
    fn available(&self, input_blocked: bool) -> bool {
        self.offered && !self.pending && !input_blocked
    }

    /// What is said while the request goes on.
    fn text(phase: nuvira_proto::v1::elevate_state::Phase) -> Option<&'static str> {
        use nuvira_proto::v1::elevate_state::Phase;
        match phase {
            Phase::Asked => Some("viewer.elevate_asked"),
            Phase::Prompt => Some("viewer.elevate_prompt"),
            Phase::Starting => Some("viewer.elevate_starting"),
            // Failed says why; a phase of a newer agent says nothing.
            Phase::Failed | Phase::Unspecified => None,
        }
    }
}

/// The remote resolution adapted to the window (toolbar button, `--adapt-resolution`).
#[derive(Default)]
struct Adapt {
    /// The technician wants it (remembered in the preferences).
    wanted: bool,
    /// The agent can do it (Hello.resolution).
    available: bool,
    /// The session allows it now (Permissions: the person there may switch it off).
    allowed: bool,
    /// Last size asked for (0x0: put back), `None` if nothing was asked in this session
    /// or on this screen.
    sent: Option<(u32, u32)>,
    /// Screen being shown.
    display: u32,
    /// Latest scheduled request (see [`App::schedule_adapt`]).
    generation: u64,
    /// A request is waiting for its answer: what comes back is said on screen.
    waiting: bool,
    /// The last request came from the button: going back is said on screen too.
    asked_by_click: bool,
}

/// Choices of the viewer kept between sessions (`viewer.json` in the data folder).
mod prefs;

impl ApplicationHandler<NetEvent> for App {
    /// GTK has its own connection to the X server: its events are handled here, and
    /// the loop wakes up at least every 16 ms so that the WebViews answer even
    /// while no frames arrive.
    #[cfg(target_os = "linux")]
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
        event_loop.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(16),
        ));
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() || !self.terminals.is_empty() || self.tools.is_open() {
            return;
        }
        if self.terminal_only {
            #[cfg(target_os = "macos")]
            {
                dock_icon();
                menu_bar();
            }
            let connecting = tf("viewer.connecting", &[("agent", &self.shown())]);
            // Without the screen the Tools window waits for the agent (an older one
            // gets a terminal instead once connected); `--terminal` a terminal.
            let opened = match self.no_screen {
                true => {
                    let shown = self.shown();
                    self.tools.set_agent(&shown);
                    self.tools.open(event_loop, self.proxy.clone(), None).map(|()| self.tools.status(&connecting))
                }
                false => {
                    let title = tf("term.title", &[("agent", &self.shown())]);
                    self.terminals.open(event_loop, self.proxy.clone(), &title, &connecting)
                }
            };
            if let Err(e) = opened {
                error!("window not available: {e:#}");
                self.exit_reason = Some(format!("window not available: {e:#}"));
                event_loop.exit();
                return;
            }
            if let Some((target, password)) = self.connect.take() {
                let session = net::start(
                    target,
                    password,
                    self.proxy.clone(),
                    self.slot.clone(),
                    self.recording.switch.clone(),
                    (true, self.no_screen),
                );
                self.input = Some(session.input);
                self.control = Some(session.control.clone());
                self.term_link = Some(session.terminals);
                self.tunnel_link = Some(session.tunnels);
                self.sys_link = Some(session.systools);
                self.fm.connect(filemanager::Link {
                    control: session.control,
                    files: session.files.clone(),
                    downloads: session.downloads.clone(),
                });
                self.files = Some(session.files);
                self.net_thread = session.thread;
            }
            return;
        }
        #[cfg(target_os = "macos")]
        {
            dock_icon();
            menu_bar();
        }
        let attrs = window_attributes()
            .with_title(tf("viewer.title_connecting", &[("agent", &self.shown())]))
            .with_inner_size(winit::dpi::LogicalSize::new(self.window_size.0, self.window_size.1));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                error!("window not created: {e}");
                event_loop.exit();
                return;
            }
        };
        // The size it was created with is the viewer's (Windows sets it after a default
        // one): recorded now, before the toolbar's web views take their time, so that
        // a resize by hand meanwhile is the person's.
        self.auto_size.created(window.inner_size(), Instant::now());
        match Renderer::new(window.clone()) {
            Ok((mut r, info)) => {
                info!("rendering with {info}");
                self.report.renderer = Some(info);
                r.set_view(self.view);
                self.renderer = Some(r);
            }
            Err(e) => {
                error!("rendering not available: {e:#}");
                self.exit_reason = Some(format!("rendering not available: {e:#}"));
                event_loop.exit();
                return;
            }
        }
        match toolbar::Toolbar::new(window.clone(), self.proxy.clone(), prefs::load().tab_position) {
            Ok(toolbar) => {
                toolbar.update(&format!("{{name:{}}}", toolbar::js_string(&self.shown())));
                self.toolbar = Some(toolbar);
            }
            // The session stays usable (Ctrl+Alt+End, closing the window).
            Err(e) => error!("toolbar not available: {e:#}"),
        }
        match toolbar::ChatPanel::new(window.clone(), self.proxy.clone()) {
            Ok(chat) => self.chat = Some(chat),
            Err(e) => error!("chat not available: {e:#}"),
        }
        match toolbar::Menu::new(window.clone(), self.proxy.clone()) {
            Ok(menu) => self.menu = Some(menu),
            Err(e) => error!("menu not available: {e:#}"),
        }
        let connecting = tf("viewer.connecting", &[("agent", &self.shown())]);
        match toolbar::Notice::new(window.clone(), self.proxy.clone(), &connecting) {
            Ok(notice) => self.notice = Some(notice),
            Err(e) => debug!("notice not available: {e:#}"),
        }
        self.auto_size.busy_until(Instant::now());
        self.window = Some(window);
        #[cfg(windows)]
        {
            self.win_keys = win_keys::WinKeyHook::install(self.proxy.clone());
        }
        // The default size can be larger than the screen (125% on a 1366x768 laptop).
        self.keep_in_work_area();
        self.update_toolbar_state();
        // The connection starts only once window and rendering are ready: when the
        // network came first, the video channel was sometimes never accepted.
        // `connect` is kept: after a remote restart the viewer connects again the same way.
        self.start_session();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: NetEvent) {
        self.net_event(event_loop, event);
        self.recover_renderer();
        #[cfg(windows)]
        self.sync_win_keys();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        match &event {
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => scale::changed(id, *scale_factor),
            WindowEvent::Destroyed => scale::forget(id),
            _ => {}
        }
        self.window_input(event_loop, id, event);
        self.recover_renderer();
        #[cfg(windows)]
        self.sync_win_keys();
    }

    /// X11's raw buttons (only X11 gives `Button` device events on Linux).
    #[cfg(target_os = "linux")]
    fn device_event(
        &mut self,
        _: &ActiveEventLoop,
        _: winit::event::DeviceId,
        event: winit::event::DeviceEvent,
    ) {
        if let winit::event::DeviceEvent::Button { button, state } = event {
            self.button_wheel.raw_button(button, state.is_pressed(), std::time::Instant::now());
        }
    }
}

/// What the window and the app say when the session closed with `reason`: "Session
/// closed: …", or, when the person at the PC ended it, only that (as the web page
/// says it).
fn closed_text(reason: &str) -> String {
    match reason == t("agent.ended_at_computer") {
        true => reason.to_string(),
        false => tf("viewer.session_closed", &[("reason", reason)]),
    }
}

struct Stats {
    since: Instant,
    frames: u32,
    bytes: usize,
    latency_us: u64,
    encode_us: u64,
    decode_us: u64,
}

impl Stats {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0, bytes: 0, latency_us: 0, encode_us: 0, decode_us: 0 }
    }

    fn fps(&self) -> f64 {
        self.frames as f64 / self.since.elapsed().as_secs_f64().max(0.001)
    }

    fn mbps(&self) -> f64 {
        self.bytes as f64 * 8.0 / self.since.elapsed().as_secs_f64().max(0.001) / 1e6
    }
}

/// The remote computer's name for the windows: "PC-MARINO — DESKTOP-1" (address
/// book name — computer name); the computer name alone when it is in no book (or
/// has the same name there); the book name alone until the agent says its name;
/// `typed` (ID or alias) when there is neither.
fn shown_name(book: &str, computer: Option<&str>, typed: &str) -> String {
    match (book.is_empty(), computer.filter(|c| !c.is_empty())) {
        (false, Some(c)) if c != book => format!("{book} — {c}"),
        (false, _) => book.to_string(),
        (true, Some(c)) => c.to_string(),
        (true, None) => typed.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_name_has_both_names() {
        let both = shown_name("PC-MARINO", Some("DESKTOP-IRO1JTF"), "914650388");
        assert_eq!(both, "PC-MARINO — DESKTOP-IRO1JTF");
        assert_eq!(shown_name("", Some("DESKTOP-IRO1JTF"), "914650388"), "DESKTOP-IRO1JTF");
        assert_eq!(shown_name("PC-MARINO", None, "914650388"), "PC-MARINO");
        assert_eq!(shown_name("LAB", Some("LAB"), "914650388"), "LAB");
        assert_eq!(shown_name("", None, "914650388"), "914650388");
        assert_eq!(shown_name("", Some(""), "lab9"), "lab9");
    }

    /// Cmd+Q, Cmd+H and Option+Cmd+H go to the remote computer: no menu of the
    /// viewer may take them first (macOS 26.7.4, 2026-12-16: Cmd+Q quit the viewer).
    #[test]
    fn macos_viewer_has_no_menu_taking_remote_shortcuts() {
        assert!(!macos_default_menu());
    }

    #[test]
    fn view_size_asks_whole_screen_when_little_larger() {
        // 1920x1080 in a maximised 1920x1008 area: whole screen, reduced here.
        assert_eq!(view_size_to_ask((1920, 1008), (1920, 1080)), (0, 0));
        // 2560x1440 in the same area (0.70): still whole.
        assert_eq!(view_size_to_ask((1920, 1008), (2560, 1440)), (0, 0));
        // 3840x2160 (0.47): the agent reduces it.
        assert_eq!(view_size_to_ask((1920, 1008), (3840, 2160)), (1920, 1008));
        // The window holds the screen, or the screen is not known yet: as before.
        assert_eq!(view_size_to_ask((1920, 1080), (1280, 720)), (1920, 1080));
        assert_eq!(view_size_to_ask((1794, 1008), (0, 0)), (1794, 1008));
    }

    /// A lost connection is asked for every 2 s for 20 s, then every 6 s: 2
    /// minutes stay within a server's 10 requests a minute (15 at once); a
    /// refusal for too many requests waits 7 s whatever the kind of wait.
    #[test]
    fn reconnection_pace_stays_within_the_server_allowance() {
        let s = Duration::from_secs;
        assert_eq!(Rejoin::Lost.pause_after(true, s(0), false, None), s(1));
        assert_eq!(Rejoin::Lost.pause_after(false, s(10), false, None), s(2));
        assert_eq!(Rejoin::Lost.pause_after(false, s(25), false, None), s(6));
        assert_eq!(Rejoin::Lost.pause_after(false, s(5), true, None), s(7));
        // A session on the local network: searched there the whole attempt.
        let round = Some(net::LAN_FIRST_WAIT);
        assert_eq!(Rejoin::Lost.pause_after(false, s(10), false, round), s(0));
        assert_eq!(Rejoin::Lost.pause_after(false, s(25), false, round), s(1));
        assert_eq!(Rejoin::Lost.pause_after(false, s(25), true, round), s(7), "rate limited");
        // A short round (refused, or the server answered): as before.
        let short = Some(Duration::from_millis(300));
        assert_eq!(Rejoin::Lost.pause_after(false, s(10), false, short), s(2));
        assert_eq!(Rejoin::Lost.pause_after(false, s(25), false, short), s(6));
        assert_eq!(Rejoin::Restart.pause_after(false, s(300), false, None), s(6));
        assert_eq!(Rejoin::Restart.pause_after(false, s(300), true, None), s(7));
        assert_eq!(Rejoin::Restart.pause_after(true, s(0), false, None), RESTART_FIRST_TRY);
        assert_eq!(Rejoin::Restart.pause_after(false, s(30), false, None), RESTART_QUICK_RETRY);
        assert!(RESTART_QUICK_RETRY <= s(2));
        // The attempts of 2 minutes against a bucket of 15, 10 a minute.
        let (mut t, mut tokens, mut refused) = (0.0f64, 15.0f64, 0);
        let mut last = 0.0;
        while t < 120.0 {
            tokens = (tokens + (t - last) / 6.0).min(15.0);
            last = t;
            if tokens >= 1.0 { tokens -= 1.0 } else { refused += 1 }
            t += Rejoin::Lost.pause_after(t == 0.0, Duration::from_secs_f64(t), false, None).as_secs_f64();
        }
        assert_eq!(refused, 0);
        // After an agent that leaves for the next one: quick at first, then within
        // the allowance for the 3 minutes of a slow sign-in, with attempts that
        // fail at once (the server says the computer is not there yet).
        for rejoin in [Rejoin::SignIn, Rejoin::Agent] {
            let (mut t, mut tokens, mut refused, mut asked) = (0.0f64, 15.0f64, 0, 0);
            let mut last = 0.0;
            t += rejoin.pause_after(true, s(0), false, None).as_secs_f64();
            while t < 180.0 {
                tokens = (tokens + (t - last) / 6.0).min(15.0);
                last = t;
                if tokens >= 1.0 { tokens -= 1.0 } else { refused += 1 }
                asked += 1;
                t += 0.1;
                t += rejoin.pause_after(false, Duration::from_secs_f64(t), false, None).as_secs_f64();
            }
            assert_eq!(refused, 0, "{rejoin:?}");
            assert!(asked >= 5, "{rejoin:?}: {asked}");
        }
        let quick = Rejoin::Agent.pause_after(false, Duration::from_millis(500), false, None);
        assert_eq!(quick, SMOOTH_QUICK_RETRY);
        assert!(SMOOTH_QUICK_RETRY <= Duration::from_millis(500));
        // A restart of the computer: the 10 minutes, with attempts that fail at once
        // (the server says the computer is not there yet), or that each search the
        // local network for their whole time and then ask the server, the first
        // one after its 20 s.
        for (attempt, lan_round) in [(0.1, None), (2.5, None), (5.0, Some(net::LAN_FIRST_WAIT))] {
            let (mut tokens, mut refused, mut asked) = (15.0f64, 0, 0);
            let mut t = Rejoin::Restart.pause_after(true, s(0), false, None).as_secs_f64();
            let (mut last, mut quick_gap) = (0.0f64, 0.0f64);
            while t < RESTART_WAIT.as_secs_f64() {
                tokens = (tokens + (t - last) / 6.0).min(15.0);
                last = t;
                if tokens >= 1.0 {
                    tokens -= 1.0
                } else {
                    refused += 1
                }
                asked += 1;
                t += attempt;
                let pause = Rejoin::Restart.pause_after(false, Duration::from_secs_f64(t), false, lan_round);
                if t < RESTART_QUICK.as_secs_f64() {
                    quick_gap = quick_gap.max(pause.as_secs_f64());
                }
                t += pause.as_secs_f64();
            }
            assert_eq!(refused, 0, "attempts of {attempt} s");
            assert!(asked >= 60, "{asked}");
            assert!(quick_gap <= 2.0, "at most 2 s between the attempts at first: {quick_gap}");
        }
    }

    /// The person at the PC ended the session (Phase 7 F-END-MSG): the window and
    /// the app say only that, as the web page does; any other end "Session
    /// closed: …" as before.
    #[test]
    fn the_end_at_the_computer_is_said_alone() {
        let at_computer = nuvira_i18n::message("@agent.ended_at_computer");
        assert_ne!(at_computer, "@agent.ended_at_computer", "the key is translated");
        assert_eq!(closed_text(&at_computer), at_computer);
        let other = nuvira_i18n::message("@agent.busy");
        assert_eq!(closed_text(&other), tf("viewer.session_closed", &[("reason", &other)]));
        assert_eq!(closed_text("session ended"), tf("viewer.session_closed", &[("reason", "session ended")]));
    }

    /// The session in progress there is closing ("@agent.previous_closing", as
    /// `NetEvent::Disconnected` has it, translated): the window waits and asks
    /// again, a little longer than the agent's 10 s to end the dead session, with
    /// texts of its own; busy stays an end.
    #[test]
    fn a_closing_session_is_waited_for() {
        let closing = nuvira_i18n::message("@agent.previous_closing");
        assert_ne!(closing, "@agent.previous_closing", "the key is translated");
        assert_eq!(Rejoin::of_reason(&closing), Some(Rejoin::Closing));
        assert_eq!(Rejoin::of_reason(&nuvira_i18n::message("@agent.busy")), None);
        let (first, retry, wait) = Rejoin::Closing.timing();
        assert!(first <= Duration::from_secs(2) && retry <= Duration::from_secs(2));
        assert!(wait > Duration::from_secs(10) && wait <= Duration::from_secs(30), "{wait:?}");
        for key in Rejoin::Closing.texts() {
            assert_ne!(t(key), key, "{key} exists");
        }
        assert!(tf(Rejoin::Closing.texts()[0], &[("agent", "pc-1")]).contains("pc-1"));
    }

    /// A network loss: the window says it is reconnecting and tries for the 2
    /// minutes the agent keeps the session, with texts of its own in every
    /// language; the token goes before the password, which follows it.
    #[test]
    fn a_lost_connection_is_waited_for_two_minutes() {
        let s = Duration::from_secs;
        let (first, retry, wait) = Rejoin::Lost.timing();
        assert!(first <= Duration::from_secs(2) && retry <= Duration::from_secs(2));
        assert_eq!(wait, Duration::from_secs(120));
        for key in Rejoin::Lost.texts() {
            assert_ne!(t(key), key, "{key} exists");
        }
        assert!(tf(Rejoin::Lost.texts()[3], &[("agent", "pc-1"), ("reason", "x")]).contains("pc-1"));
        // Refused rather than not reached: no "within 2 minutes".
        assert_eq!(Rejoin::Lost.not_back_text(true, false, s(5)), "viewer.lost_not_back");
        assert_eq!(Rejoin::Lost.not_back_text(false, false, s(5)), "viewer.lost_refused");
        // The token refused 2 s after the loss: the agent started again (LAN round
        // 2026-12-23), not "too much time"; near the end of the 2 minutes as before.
        assert_eq!(Rejoin::Lost.not_back_text(false, true, s(2)), "viewer.lost_not_kept");
        assert_eq!(Rejoin::Lost.not_back_text(false, true, s(115)), "viewer.lost_refused");
        assert_eq!(Rejoin::Lost.not_back_text(true, true, s(2)), "viewer.lost_not_back");
        assert_eq!(Rejoin::Restart.not_back_text(false, false, s(5)), "viewer.restart_not_back");
        assert_eq!(Rejoin::Agent.not_back_text(false, true, s(2)), "viewer.confirm_again");
        assert_eq!(Rejoin::Restart.not_back_text(true, true, s(5)), "viewer.restart_not_back");
        assert!(tf("viewer.lost_not_kept", &[("agent", "pc-1")]).contains("pc-1"));
        assert!(tf("viewer.confirm_again", &[("agent", "pc-1")]).contains("pc-1"));
        let expired = format!("access denied: {}", t("agent.reconnect_expired"));
        let wrong = format!("access denied: {}", t("agent.wrong_password"));
        assert!(Rejoin::Agent.needs_confirmation(&expired) && Rejoin::Restart.needs_confirmation(&expired));
        assert!(Rejoin::Agent.needs_confirmation(&wrong), "through the server, after the agent started again");
        assert!(!Rejoin::Restart.needs_confirmation(&wrong) && !Rejoin::Lost.needs_confirmation(&wrong));
        assert!(!Rejoin::Agent.needs_confirmation("access denied: busy"));
        let refused = tf("viewer.lost_refused", &[("agent", "pc-1"), ("reason", "expired")]);
        assert!(
            refused.contains("pc-1") && refused.contains("expired") && !refused.contains('2'),
            "{refused}"
        );
        assert_ne!(t("agent.reconnect_expired"), "agent.reconnect_expired");
        assert_eq!(Rejoin::of_reason(&nuvira_i18n::message("@agent.reconnect_expired")), None, "an end");
    }

    /// Only a lost connection reconnects: a timeout (this side's watch or QUIC's),
    /// a reset, the agent's own watch; not an end by either side.
    #[test]
    fn what_a_lost_connection_is() {
        use quinn::{ApplicationClose, ConnectionError, VarInt};
        let lost = |e: ConnectionError| net::connection_lost(&anyhow::Error::new(e).context("receiving video"));
        assert!(lost(ConnectionError::TimedOut));
        assert!(lost(ConnectionError::Reset));
        let closed = |code: u32| ConnectionError::ApplicationClosed(ApplicationClose {
            error_code: VarInt::from_u32(code),
            reason: Default::default(),
        });
        assert!(lost(closed(nuvira_transport::liveness::SILENT_PEER_CODE)));
        assert!(!lost(closed(0)), "a normal end");
        assert!(!lost(ConnectionError::LocallyClosed));
        let read = anyhow::Error::new(quinn::ReadError::ConnectionLost(ConnectionError::TimedOut));
        assert!(net::connection_lost(&read));
        assert!(!net::connection_lost(&anyhow::anyhow!("the session was ended at the remote computer")));
    }

    /// The datagram loops (sound, video as datagrams) end the session as a loss
    /// when the agent's watch closed the connection, as the streams do; an end
    /// by either side stays an end.
    #[test]
    fn the_agents_watch_ends_the_datagrams_as_a_loss() {
        use quinn::{ApplicationClose, ConnectionError, VarInt};
        let closed = |code: u32| ConnectionError::ApplicationClosed(ApplicationClose {
            error_code: VarInt::from_u32(code),
            reason: Default::default(),
        });
        let watch = net::datagrams_ended(closed(nuvira_transport::liveness::SILENT_PEER_CODE))
            .expect_err("the agent's watch is a loss");
        assert!(net::connection_lost(&watch.context("receiving video")));
        assert!(net::datagrams_ended(closed(0)).is_ok(), "a normal end");
        assert!(net::datagrams_ended(ConnectionError::LocallyClosed).is_ok(), "closed here");
        let timed_out = net::datagrams_ended(ConnectionError::TimedOut).expect_err("a timeout");
        assert!(net::connection_lost(&timed_out));
    }

    /// A reset (the agent's endpoint no longer knew the connection) is told
    /// apart from a timeout: on the local network it means the agent ended it.
    #[test]
    fn a_reset_is_not_a_timeout() {
        use quinn::ConnectionError;
        let reset = |e: ConnectionError| {
            net::connection_reset(&anyhow::Error::new(e).context("streams from the agent"))
        };
        assert!(reset(ConnectionError::Reset));
        assert!(!reset(ConnectionError::TimedOut));
        assert!(!reset(ConnectionError::LocallyClosed));
        let read = anyhow::Error::new(quinn::ReadError::ConnectionLost(ConnectionError::Reset));
        assert!(net::connection_reset(&read));
    }

    /// After an attempt that searched the local network for the whole time the
    /// next one starts at once; the server is still asked no more often than
    /// every 5 s (as 4 s and a 1 s pause before), and a refusal for too many
    /// requests still waits.
    #[test]
    fn after_a_whole_search_on_the_local_network_at_once() {
        let s = Duration::from_secs;
        let round = Some(net::LAN_FIRST_WAIT);
        assert!(net::LAN_FIRST_WAIT >= s(5));
        assert_eq!(Rejoin::Agent.pause_after(false, s(10), false, round), Duration::ZERO);
        assert_eq!(Rejoin::SignIn.pause_after(false, s(10), false, round), Duration::ZERO);
        assert_eq!(Rejoin::Agent.pause_after(false, s(10), true, round), s(7));
        // A shorter attempt (the server answered first), or none on the local network.
        assert_eq!(Rejoin::Agent.pause_after(false, s(10), false, Some(s(1))), s(1));
        assert_eq!(Rejoin::Agent.pause_after(false, s(10), false, None), s(1));
        assert_eq!(Rejoin::Agent.pause_after(false, s(1), false, None), SMOOTH_QUICK_RETRY);
        assert_eq!(Rejoin::SignIn.pause_after(false, s(60), false, None), SMOOTH_SLOW_RETRY);
        // A restart of the computer: at once while the quick attempts last, then
        // after 1 s (the server asked at most every 6 s); not the first attempt.
        assert_eq!(Rejoin::Restart.pause_after(false, s(30), false, round), Duration::ZERO);
        assert_eq!(Rejoin::Restart.pause_after(false, s(90), false, round), s(1));
        assert_eq!(Rejoin::Restart.pause_after(false, s(30), true, round), s(7));
        assert_eq!(Rejoin::Agent.pause_after(true, s(0), false, round), SMOOTH_FIRST_TRY);
    }
}
