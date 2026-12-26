//! Remote desktop session through xdg-desktop-portal, for Wayland desktops, where
//! programs cannot read the screen or move the mouse by themselves. One session
//! gives both: the screen as a PipeWire stream and mouse and keyboard injection.
//!
//! The person at the computer allows it in a system dialog. The portal then gives
//! a restore token, kept in the data folder: later sessions start without asking,
//! until the person revokes the permission in the system settings.
//!
//! The portal is asynchronous (D-Bus): the session lives in its own thread with a
//! small Tokio runtime, and the rest of the program talks to it through a channel,
//! from any thread, with or without a runtime of its own.
//!
//! For unattended access on GNOME the session is opened through GNOME's own API
//! instead ([`mutter`]), and at the sign-in screen of SDDM on Wayland through
//! KWin's own protocols ([`kwin`]), see [`set_direct`].
#![cfg(target_os = "linux")]

pub use nuvira_pointer as cursor;
pub mod display_config;
mod kwin;
mod mutter;
mod permission;
pub mod plasma;

use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, NotifyKeyboardKeycodeOptions, NotifyKeyboardKeysymOptions,
    NotifyPointerAxisDiscreteOptions, NotifyPointerAxisOptions, NotifyPointerButtonOptions,
    NotifyPointerMotionAbsoluteOptions, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{CreateSessionOptions, PersistMode};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

pub use ashpd::desktop::remote_desktop::Axis as WheelAxis;

/// A screen shared in the session (the person may choose several).
#[derive(Debug, Clone, Copy)]
pub struct Screen {
    /// PipeWire node of its stream.
    pub node_id: u32,
    /// Position and size in the desktop's logical coordinates (those of the mouse).
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

enum Cmd {
    PipeWire(std::sync::mpsc::Sender<Result<OwnedFd>>),
    /// On the screen at that index of the session, in its logical coordinates.
    Motion(usize, f64, f64),
    Button(i32, bool),
    Wheel(Axis, i32),
    Scroll(f64, f64),
    Key(i32, bool),
    Keysym(i32, bool),
}

/// Commands waiting for the session's thread. Few: what is in here is still
/// typed after the keyboard and mouse are switched off.
const QUEUE: usize = 32;

/// An open session. It closes when the last `Arc` is dropped.
pub struct Session {
    cmds: mpsc::Sender<Cmd>,
    /// The shared screens, left to right (see [`sort_screens`]).
    screens: Vec<Screen>,
    /// The real pixel size of each screen, once its stream told it (the session
    /// gives logical sizes, smaller with a display scale above 100%).
    pixels: Mutex<Vec<Option<(u32, u32)>>>,
    /// False once the system closed the session (the person stopped sharing, or
    /// the screen stream ended).
    open: Arc<AtomicBool>,
    /// Another session would show the system's dialog again: the person allowed this
    /// one only.
    asks_again: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
}

static CURRENT: Mutex<Weak<Session>> = Mutex::new(Weak::new());

/// Held while a session opens, one at a time. Not [`CURRENT`]: the dialog may be on
/// screen for a minute, and the input and the list of the screens look there.
static OPENING: Mutex<()> = Mutex::new(());

/// Counts the calls of [`forget`]: a session that was opening then is not kept.
static FORGOTTEN: AtomicU64 = AtomicU64::new(0);

/// The most a session may take to open. Each way bounds its own steps, the longest a
/// saved permission tried twice and then the dialog (about two minutes): this is for
/// one that does not come back all the same.
const OPEN_LIMIT: Duration = Duration::from_secs(180);

/// Sessions through GNOME's own remote desktop API when it is there (unattended
/// access: the agent of the user service and of GDM's sign-in screen), with the
/// portal as the fallback on other desktops.
static DIRECT: AtomicBool = AtomicBool::new(false);

pub fn set_direct(direct: bool) {
    DIRECT.store(direct, Ordering::Relaxed);
}

/// The open session, or a new one. With `ask` the system dialog is shown when
/// there is no saved permission or it is not accepted, and the person's answer is
/// awaited; without it only the saved permission is tried (resuming after the
/// screen was locked: GNOME refuses it while locked, and a dialog at every lock
/// would be a nuisance).
pub fn session(token_file: PathBuf, ask: bool) -> Result<Arc<Session>> {
    let _opening = OPENING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = current() {
        debug!("portal session reused");
        return Ok(session);
    }
    let forgotten = FORGOTTEN.load(Ordering::SeqCst);
    let session = Arc::new(Session::start(token_file, ask)?);
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if FORGOTTEN.load(Ordering::SeqCst) == forgotten {
        *current = Arc::downgrade(&session);
    }
    Ok(session)
}

/// The screens changed (a resolution): the next capture opens a new session,
/// whose screens have the new sizes; this one closes once its users let it go.
pub fn forget() {
    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    FORGOTTEN.fetch_add(1, Ordering::SeqCst);
    *current = Weak::new();
}

/// The screens changed at the computer: [`forget`]s the session, unless the next one
/// would ask the person again, in the middle of the remote control (this one goes on
/// then, with the sizes it had). True if the next one is new.
pub fn renew() -> bool {
    if let Some(session) = current()
        && session.asks_again.load(Ordering::Relaxed)
    {
        warn!("the screens changed, but this permission is for one session only: the pointer may be off");
        return false;
    }
    forget();
    true
}

/// The open session, if there is one.
pub fn current() -> Option<Arc<Session>> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).upgrade().filter(|s| s.is_open())
}

impl Session {
    fn start(token_file: PathBuf, ask: bool) -> Result<Self> {
        if DIRECT.load(Ordering::Relaxed) {
            match Self::spawn("mutter", OPEN_LIMIT, mutter::run) {
                Ok(session) => return Ok(session),
                Err(e) => info!("GNOME's remote desktop API not used ({e:#})"),
            }
            match Self::spawn("kwin", OPEN_LIMIT, kwin::run) {
                Ok(session) => return Ok(session),
                Err(e) => info!("KWin's remote control protocols not used ({e:#}): through the portal"),
            }
        }
        let saved = Arc::new(AtomicBool::new(false));
        let thread_saved = saved.clone();
        let session = Self::spawn("portal", OPEN_LIMIT, move |ready, rx, open| {
            run(token_file, ask, ready, rx, open, &thread_saved)
        })?;
        session.asks_again.store(!saved.load(Ordering::Relaxed), Ordering::Relaxed);
        Ok(session)
    }

    fn spawn(
        name: &str,
        limit: Duration,
        body: impl FnOnce(std::sync::mpsc::Sender<Result<Vec<Screen>>>, mpsc::Receiver<Cmd>, &AtomicBool)
        + Send
        + 'static,
    ) -> Result<Self> {
        let (cmds, rx) = mpsc::channel(QUEUE);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let open = Arc::new(AtomicBool::new(true));
        let thread_open = open.clone();
        let thread =
            std::thread::Builder::new().name(name.into()).spawn(move || body(ready_tx, rx, &thread_open))?;
        let answer = match ready_rx.recv_timeout(limit) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Disconnected) => Err(anyhow!("{name} thread ended")),
            // Not joined: it is stuck. If it ever starts, it finds its commands closed
            // and closes the session.
            Err(RecvTimeoutError::Timeout) => {
                bail!("no remote desktop session from {name} within {} s", limit.as_secs())
            }
        };
        let screens = match answer {
            Ok(screens) if !screens.is_empty() => screens,
            Ok(_) => {
                let _ = thread.join();
                bail!("no screen shared");
            }
            Err(e) => {
                let _ = thread.join();
                return Err(e);
            }
        };
        let last = LAST_PIXELS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let pixels = Mutex::new(known_pixels(&screens, &last));
        let thread = Mutex::new(Some(thread));
        Ok(Self { cmds, screens, pixels, open, asks_again: AtomicBool::new(false), thread })
    }

    /// The first shared screen (the leftmost).
    pub fn screen(&self) -> Screen {
        self.screens[0]
    }

    pub fn screens(&self) -> &[Screen] {
        &self.screens
    }

    /// The capture learnt the pixel size of a screen's stream.
    pub fn set_pixels(&self, index: usize, width: u32, height: u32) {
        let mut pixels = self.pixels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = pixels.get_mut(index) {
            *slot = Some((width, height));
        }
        let known =
            self.screens.iter().zip(pixels.iter()).filter_map(|(s, size)| size.map(|size| (*s, size)));
        *LAST_PIXELS.lock().unwrap_or_else(|e| e.into_inner()) = known.collect();
    }

    /// A screen streamed alone: its logical position, which no other screen has and
    /// no stream changes, and its pixel size (the logical one until the stream told
    /// it). For all of them see [`Session::pixel_rects`].
    pub fn pixel_rect(&self, index: usize) -> Option<PixelRect> {
        let screen = self.screens.get(index)?;
        let pixels = self.pixels.lock().unwrap_or_else(|e| e.into_inner()).get(index).copied().flatten();
        let (w, h) = pixels.unwrap_or((screen.width, screen.height));
        Some((screen.left, screen.top, w, h))
    }

    /// Where every screen is in the picture of all of them, as [`pixel_rects`] says.
    pub fn pixel_rects(&self) -> Vec<PixelRect> {
        pixel_rects(&self.screens, &self.pixels.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }

    /// A new connection to PipeWire that can see only the shared screen.
    pub fn pipewire(&self) -> Result<OwnedFd> {
        let closed = || anyhow!("portal session closed");
        let (tx, rx) = std::sync::mpsc::channel();
        if !self.send(Cmd::PipeWire(tx)) {
            return Err(closed());
        }
        match rx.recv_timeout(PIPEWIRE_TIMEOUT) {
            Ok(fd) => fd,
            Err(RecvTimeoutError::Timeout) => Err(anyhow!("no PipeWire connection from the portal")),
            Err(RecvTimeoutError::Disconnected) => Err(closed()),
        }
    }

    /// Waits while the queue is full; false once the session is closed. Not
    /// tokio's blocking send, which panics on a thread of a runtime.
    fn send(&self, mut cmd: Cmd) -> bool {
        use mpsc::error::TrySendError;
        loop {
            match self.cmds.try_send(cmd) {
                Ok(()) => return true,
                Err(TrySendError::Closed(_)) => return false,
                Err(TrySendError::Full(back)) => cmd = back,
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Mouse position in logical coordinates of the shared screen at `screen`.
    pub fn pointer_motion(&self, screen: usize, x: f64, y: f64) {
        self.send(Cmd::Motion(screen, x, y));
    }

    /// `button` is a Linux input code (`BTN_LEFT` = 0x110...).
    pub fn pointer_button(&self, button: i32, down: bool) {
        self.send(Cmd::Button(button, down));
    }

    /// Wheel notches; positive is down or right.
    pub fn wheel(&self, axis: WheelAxis, steps: i32) {
        self.send(Cmd::Wheel(axis, steps));
    }

    /// Smooth scrolling in pixels; positive is down or right.
    pub fn scroll(&self, dx: f64, dy: f64) {
        self.send(Cmd::Scroll(dx, dy));
    }

    /// `keycode` is a Linux input code (`KEY_A` = 30...).
    pub fn key(&self, keycode: i32, down: bool) {
        self.send(Cmd::Key(keycode, down));
    }

    /// An X keysym (a Unicode character is 0x01000000 + its code point): the
    /// compositor finds or makes a key for it, whatever the layout.
    pub fn keysym(&self, keysym: i32, down: bool) {
        self.send(Cmd::Keysym(keysym, down));
    }
}

/// Left, top, width and height, in pixels.
pub type PixelRect = (i32, i32, u32, u32);

/// The screens side by side in one picture, each in its own pixels (`pixels`, the
/// logical size until its stream told it): the clicks on that picture are found on
/// the same places. The logical positions are multiplied by one factor for all, the
/// largest scale among them (pixels over logical size): each screen's own scale put
/// a screen at 100% to the right of one at 200% over it. Screens with a smaller
/// scale have some black around.
pub fn pixel_rects(screens: &[Screen], pixels: &[Option<(u32, u32)>]) -> Vec<PixelRect> {
    let size = |i: usize| pixels.get(i).copied().flatten().unwrap_or((screens[i].width, screens[i].height));
    // Across and down apart: a logical size is rounded, and the two may differ a
    // little (1366x768 at 125% is 1093x614).
    let largest = |side: fn((u32, u32)) -> u32| {
        let scales = (0..screens.len()).filter_map(|i| {
            let logical = side((screens[i].width, screens[i].height));
            (logical > 0).then(|| f64::from(side(size(i))) / f64::from(logical))
        });
        scales.reduce(f64::max).unwrap_or(1.0)
    };
    let (across, down) = (largest(|s| s.0), largest(|s| s.1));
    let at = |v: i32, factor: f64| (f64::from(v) * factor).round() as i32;
    (0..screens.len())
        .map(|i| (at(screens[i].left, across), at(screens[i].top, down), size(i).0, size(i).1))
        .collect()
}

/// The pixel sizes the streams of the last session told, for the same screens in the
/// next one (after a lock, a stream that did not start): until each stream starts,
/// the places of the others in the picture of all would be wrong.
static LAST_PIXELS: Mutex<Vec<(Screen, (u32, u32))>> = Mutex::new(Vec::new());

/// The pixel sizes known for `screens` from the last session (see [`LAST_PIXELS`]).
fn known_pixels(screens: &[Screen], last: &[(Screen, (u32, u32))]) -> Vec<Option<(u32, u32)>> {
    let place = |s: &Screen| (s.left, s.top, s.width, s.height);
    screens.iter().map(|s| last.iter().find(|(l, _)| place(l) == place(s)).map(|(_, size)| *size)).collect()
}

impl Drop for Session {
    fn drop(&mut self) {
        debug!("portal session released");
        // Closing the channel ends the thread, which closes the session.
        let (closed, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut self.cmds, closed));
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
    }
}

fn run(
    token_file: PathBuf,
    ask: bool,
    ready: std::sync::mpsc::Sender<Result<Vec<Screen>>>,
    mut cmds: mpsc::Receiver<Cmd>,
    open_flag: &AtomicBool,
    saved: &AtomicBool,
) {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e.into()));
            return;
        }
    };
    // Asked before the session opens: a notch sent as `wheel_scale` steps.
    let wheel_scale = plasma::portal_wheel_scale();
    if wheel_scale != 1 {
        info!(wheel_scale, "KDE portal before Plasma 6.9: a wheel notch sent as {wheel_scale} steps");
    }
    rt.block_on(async {
        let Opened { remote, screencast, session, screens, permission_saved } =
            match open(&token_file, ask).await {
                Ok(v) => v,
                Err(e) => {
                    let _ = ready.send(Err(for_viewer(e)));
                    return;
                }
            };
        let mut closed = match bounded(REQUEST_TIMEOUT, session.receive_closed()).await {
            Ok(closed) => closed.boxed(),
            Err(e) => {
                warn!("portal session: {e:#}");
                futures_util::stream::pending().boxed()
            }
        };
        let nodes: Vec<u32> = screens.iter().map(|s| s.node_id).collect();
        saved.store(permission_saved, Ordering::Relaxed);
        let _ = ready.send(Ok(screens));
        let mut failed = false;
        loop {
            let cmd = tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(cmd) => cmd,
                    None => break,
                },
                _ = closed.next() => {
                    info!("the system closed the remote desktop session");
                    open_flag.store(false, Ordering::Relaxed);
                    return;
                }
            };
            let result = match cmd {
                Cmd::PipeWire(reply) => {
                    let fd = screencast.open_pipe_wire_remote(&session, Default::default());
                    let _ = reply.send(
                        bounded(PIPEWIRE_TIMEOUT, fd).await.context("PipeWire connection of the portal"),
                    );
                    continue;
                }
                input => {
                    bounded(REQUEST_TIMEOUT, inject(&remote, &session, &nodes, wheel_scale, input)).await
                }
            };
            // Once is enough in the log: the same error comes for every event.
            if let Err(e) = result
                && !std::mem::replace(&mut failed, true)
            {
                warn!("portal input: {e}");
            }
        }
        open_flag.store(false, Ordering::Relaxed);
        match bounded(REQUEST_TIMEOUT, session.close()).await {
            Ok(()) => info!("portal session closed"),
            Err(e) => warn!("portal session left without closing it: {e:#}"),
        }
    });
}

/// An input event into the session (not [`Cmd::PipeWire`]).
async fn inject(
    remote: &RemoteDesktop,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    nodes: &[u32],
    wheel_scale: i32,
    cmd: Cmd,
) -> ashpd::Result<()> {
    match cmd {
        Cmd::PipeWire(_) => Ok(()),
        Cmd::Motion(index, x, y) => {
            let node = nodes.get(index).or(nodes.first()).copied().unwrap_or_default();
            let options = NotifyPointerMotionAbsoluteOptions::default();
            remote.notify_pointer_motion_absolute(session, node, x, y, options).await
        }
        Cmd::Button(button, down) => {
            let options = NotifyPointerButtonOptions::default();
            remote.notify_pointer_button(session, button, state(down), options).await
        }
        Cmd::Wheel(axis, steps) => {
            let options = NotifyPointerAxisDiscreteOptions::default();
            let steps = steps.saturating_mul(wheel_scale);
            remote.notify_pointer_axis_discrete(session, axis, steps, options).await
        }
        Cmd::Scroll(dx, dy) => {
            let options = NotifyPointerAxisOptions::default();
            remote.notify_pointer_axis(session, dx, dy, options).await
        }
        Cmd::Key(keycode, down) => {
            let options = NotifyKeyboardKeycodeOptions::default();
            remote.notify_keyboard_keycode(session, keycode, state(down), options).await
        }
        Cmd::Keysym(keysym, down) => {
            let options = NotifyKeyboardKeysymOptions::default();
            remote.notify_keyboard_keysym(session, keysym, state(down), options).await
        }
    }
}

/// Adds the "@" message the viewer shows, translated (see `nuvira_i18n::message`):
/// the person said no in the dialog, or the system did not share the screen
/// (GNOME refuses so while the screen is locked). An error that has its own
/// message already keeps it.
fn for_viewer(e: anyhow::Error) -> anyhow::Error {
    if e.chain().any(|c| c.to_string().starts_with('@')) {
        return e;
    }
    let refused = refused(&e);
    e.context(if refused { "@agent.screen_denied" } else { "@agent.screen_unavailable" })
}

/// The person said no in the dialog.
fn refused(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(c.downcast_ref(), Some(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)))
    })
}

fn state(down: bool) -> KeyState {
    if down { KeyState::Pressed } else { KeyState::Released }
}

struct Opened {
    remote: RemoteDesktop,
    screencast: Screencast,
    session: ashpd::desktop::Session<RemoteDesktop>,
    screens: Vec<Screen>,
    /// The portal gave a token for the next sessions, and it is kept.
    permission_saved: bool,
}

/// How long a session with the saved permission may take to start.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the dialog asking for a permission (none saved, or it was lost or does
/// not work) waits for the person at the computer before it is closed and the
/// technician told why.
const ASK_AGAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a request of a started session may take: the subscription to its
/// end, an input event, its close. The portal answers them at once; one left
/// unanswered held the session's thread, and the session with it: on KDE a
/// session started after a reconnection, then nothing happened for 75 s while
/// every viewer was told the previous session was still closing.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the PipeWire connection of a started session may take: as long as
/// the capture waits for it ([`Session::pipewire`]).
const PIPEWIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// A request given up after `limit` ([`NoAnswer`]).
pub(crate) async fn bounded<T, E: Into<anyhow::Error>>(
    limit: Duration,
    fut: impl std::future::Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    match tokio::time::timeout(limit, fut).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err(anyhow::Error::new(NoAnswer)),
    }
}

/// The portal did not answer within the time given (see [`open_with`]).
#[derive(Debug)]
struct NoAnswer;

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("no answer from the remote desktop portal")
    }
}

impl std::error::Error for NoAnswer {}

/// Opens the session with the saved permission; if the system no longer accepts
/// it (revoked, or the token is stale), asks again.
async fn open(token_file: &std::path::Path, ask: bool) -> Result<Opened> {
    let token = std::fs::read_to_string(token_file).ok();
    let Some(token) = token.as_deref().map(str::trim).filter(|t| !t.is_empty()) else {
        if !ask {
            bail!("no saved remote desktop permission");
        }
        // Bounded: an unanswered dialog would hold the session, and with it every
        // later viewer ("busy", "the previous session is still closing"), until
        // someone at the computer answered it or the agent restarted.
        return ask_again(token_file, "@agent.screen_permission_needed").await;
    };
    open_saved(token_file, token, ask).await
}

/// [`open`] with the saved permission `token`. A start with it that does not finish
/// loses the permission (see [`permission`]): it is written back, and on KDE Plasma
/// the start tried again. A permission that is gone (revoked, or lost before) is not
/// tried at all, so that no dialog nobody answers holds the session up: the token is
/// dropped and the person asked again, or the technician told why. Every wait is
/// bounded, and a start given up is closed (with its dialog).
async fn open_saved(token_file: &std::path::Path, token: &str, ask: bool) -> Result<Opened> {
    use permission::Before;
    let bus =
        bounded(REQUEST_TIMEOUT, ashpd::zbus::Connection::session()).await.context("D-Bus session bus")?;
    let found = bounded(REQUEST_TIMEOUT, permission::lookup(&bus, token)).await;
    let entry = match found {
        Ok(found) => match permission::before(found, permission::pending(token_file, token)) {
            Before::Restore(entry) => Some(entry),
            Before::Repair(entry) => {
                info!("putting back the saved remote desktop permission that an interrupted start left out");
                if let Err(e) = bounded(REQUEST_TIMEOUT, permission::put_back(&bus, token, &entry)).await {
                    warn!("cannot put the remote desktop permission back: {e:#}");
                }
                Some(entry)
            }
            Before::Lost => {
                info!(
                    ask,
                    "the saved remote desktop permission is no longer in the permission store \
                     (revoked, or lost): forgotten"
                );
                let _ = std::fs::remove_file(token_file);
                permission::forget_pending(token_file);
                if !ask {
                    bail!("@agent.screen_permission_lost");
                }
                return ask_again(token_file, "@agent.screen_permission_lost").await;
            }
        },
        // No store (or it does not answer): the token is tried as it is.
        Err(e) => {
            warn!(
                "the permission store not read ({e:#}): the saved remote desktop permission tried as it is"
            );
            None
        }
    };
    // Once more only on KDE, where a start was seen cut short with the next one good.
    // Elsewhere what fails is a locked screen, or a dialog for screens that changed:
    // the capture tries again later, or the person is asked.
    let attempts = if permission::is_kde() { 2 } else { 1 };
    let mut last = anyhow!("no start");
    for attempt in 1..=attempts {
        if let Some(entry) = &entry
            && let Err(e) = permission::keep_pending(token_file, token, entry)
        {
            warn!("cannot keep a copy of the remote desktop permission: {e:#}");
        }
        let e = match open_with(token_file, Some(token), RESTORE_TIMEOUT).await {
            Ok(opened) => {
                permission::forget_pending(token_file);
                return Ok(opened);
            }
            Err(e) => e,
        };
        let Some(entry) = &entry else {
            last = e;
            break;
        };
        // The portal showed its dialog all the same (the screens are not those of the
        // permission) and the person said no: not put back. On KDE the answer of a
        // start cut short is not told apart from that one.
        if refused(&e) && !permission::is_kde() {
            info!("the person refused the remote desktop: the saved permission is gone");
            permission::forget_pending(token_file);
            return Err(e);
        }
        let repaired = bounded(REQUEST_TIMEOUT, permission::after_failure(&bus, token, entry)).await;
        permission::forget_pending(token_file);
        match &repaired {
            Ok(true) if attempt < attempts => {
                info!(
                    "start with the saved remote desktop permission cut short ({e:#}): permission put back, trying again"
                )
            }
            Ok(true) => {
                info!("start with the saved remote desktop permission cut short ({e:#}): permission put back")
            }
            Ok(false) => info!("saved remote desktop permission not accepted ({e:#})"),
            Err(r) => warn!(
                "start with the saved remote desktop permission failed ({e:#}), permission not checked: {r:#}"
            ),
        }
        last = e;
        if !matches!(repaired, Ok(true)) {
            break;
        }
    }
    if !ask {
        return Err(last);
    }
    // Not deleted: GNOME refuses it also while the screen is locked. A new permission
    // replaces it.
    info!("saved remote desktop permission not working ({last:#}): asking again");
    ask_again(token_file, "@agent.screen_unavailable").await
}

/// The dialog on screen for a new permission, closed after [`ASK_AGAIN_TIMEOUT`]
/// without an answer, with `reason` for the technician.
async fn ask_again(token_file: &std::path::Path, reason: &'static str) -> Result<Opened> {
    open_with(token_file, None, ASK_AGAIN_TIMEOUT).await.map_err(|e| {
        if e.chain().any(|c| c.is::<NoAnswer>()) {
            info!(
                "nobody answered the remote desktop dialog within {} s: closed",
                ASK_AGAIN_TIMEOUT.as_secs()
            );
            e.context(reason)
        } else {
            e
        }
    })
}

/// Opens a session, with the saved permission `token` or asking for one. The whole
/// start has `limit` ([`NoAnswer`] past it), and a start that fails is closed, so
/// that a dialog it showed does not stay on screen.
async fn open_with(token_file: &std::path::Path, token: Option<&str>, limit: Duration) -> Result<Opened> {
    let deadline = tokio::time::Instant::now() + limit;
    let (remote, screencast, session) = within(deadline, async {
        // A connection of its own: ashpd's shared one belongs to the runtime that
        // made it, the thread of the first session, and once that ended every
        // later request went unanswered.
        let bus = ashpd::zbus::Connection::session().await.context("D-Bus session bus")?;
        let remote = RemoteDesktop::with_connection(bus.clone())
            .await
            .context("remote desktop portal not available")?;
        let screencast =
            Screencast::with_connection(bus).await.context("screen cast portal not available")?;
        let session = remote.create_session(CreateSessionOptions::default()).await?;
        Ok((remote, screencast, session))
    })
    .await?;
    match within(deadline, start(&remote, &screencast, &session, token_file, token)).await {
        Ok((screens, permission_saved)) => {
            Ok(Opened { remote, screencast, session, screens, permission_saved })
        }
        Err(e) => {
            let _ = tokio::time::timeout(Duration::from_secs(2), session.close()).await;
            Err(e)
        }
    }
}

/// `fut`, given up at `deadline`.
async fn within<T>(
    deadline: tokio::time::Instant,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout_at(deadline, fut).await.map_err(|_| anyhow::Error::new(NoAnswer))?
}

/// The requests of a session up to its start; the shared screens, and whether the
/// permission is saved for the next sessions.
async fn start(
    remote: &RemoteDesktop,
    screencast: &Screencast,
    session: &ashpd::desktop::Session<RemoteDesktop>,
    token_file: &std::path::Path,
    token: Option<&str>,
) -> Result<(Vec<Screen>, bool)> {
    remote
        .select_devices(
            session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token),
        )
        .await?
        .response()?;
    // The pointer as metadata when the agent wants it and the portal can.
    let metadata = cursor::wanted()
        && screencast.available_cursor_modes().await.is_ok_and(|modes| modes.contains(CursorMode::Metadata));
    cursor::set_active(metadata);
    info!(wanted = cursor::wanted(), metadata, "pointer of the screen cast");
    screencast
        .select_sources(
            session,
            SelectSourcesOptions::default()
                .set_cursor_mode(if metadata { CursorMode::Metadata } else { CursorMode::Embedded })
                .set_sources(ashpd::enumflags2::BitFlags::from(SourceType::Monitor))
                // Several screens may be shared: the viewer switches between them,
                // or shows them all.
                .set_multiple(true),
        )
        .await?
        .response()?;
    info!(restored = token.is_some(), "waiting for the remote desktop permission");
    let started = remote.start(session, None, StartOptions::default()).await?.response()?;
    let permission_saved = match started.restore_token().map(|token| write_private(token_file, token)) {
        Some(Ok(())) => true,
        Some(Err(e)) => {
            warn!("cannot keep the remote desktop permission: {e}");
            false
        }
        None => false,
    };
    let mut screens: Vec<Screen> = started
        .streams()
        .iter()
        .map(|stream| {
            let (width, height) = stream.size().unwrap_or((0, 0));
            let (left, top) = stream.position().unwrap_or((0, 0));
            Screen {
                node_id: stream.pipe_wire_node_id(),
                left,
                top,
                width: width.max(0) as u32,
                height: height.max(0) as u32,
            }
        })
        .collect();
    if screens.is_empty() {
        bail!("no screen shared");
    }
    sort_screens(&mut screens);
    info!(?screens, "remote desktop session started");
    Ok((screens, permission_saved))
}

/// The portal gives the streams in its own order, not the desktop's: KDE Plasma 6.8
/// put the monitor on the right first (seen on the MSI with two monitors,
/// 2026-12-23), so "Screen 1" in the viewer was not the main one. Left to right,
/// then top to bottom, as the X11 capture numbers its monitors.
fn sort_screens(screens: &mut [Screen]) {
    screens.sort_by_key(|s| (s.left, s.top));
}

fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    write_private_bytes(path, text.as_bytes())
}

/// Written beside and put in place whole: a full disk or a power cut in the middle
/// must not leave an empty token where a good one was.
fn write_private_bytes(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    let new = path.with_file_name(name);
    // One left by a stopped agent: made again, with our mode.
    let _ = std::fs::remove_file(&new);
    let written = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&new, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(node_id: u32, left: i32, top: i32) -> Screen {
        Screen { node_id, left, top, width: 1280, height: 1024 }
    }

    #[test]
    fn screens_left_to_right() {
        let mut screens = [at(63, 1600, 0), at(66, 0, 0)];
        sort_screens(&mut screens);
        assert_eq!(screens.map(|s| s.node_id), [66, 63]);
        let mut screens = [at(1, 0, 1200), at(2, -1280, 0), at(3, 0, 0)];
        sort_screens(&mut screens);
        assert_eq!(screens.map(|s| s.node_id), [2, 3, 1]);
    }

    fn screen(left: i32, top: i32, width: u32, height: u32) -> Screen {
        Screen { node_id: 0, left, top, width, height }
    }

    fn overlap(rects: &[PixelRect]) -> bool {
        let over = |a: &PixelRect, b: &PixelRect| {
            a.0 < b.0 + b.2 as i32
                && b.0 < a.0 + a.2 as i32
                && a.1 < b.1 + b.3 as i32
                && b.1 < a.1 + a.3 as i32
        };
        rects.iter().enumerate().any(|(i, a)| rects[i + 1..].iter().any(|b| over(a, b)))
    }

    #[test]
    fn screens_of_different_scales_do_not_overlap() {
        // 3840x2160 at 200% and 1920x1080 at 100% to its right: with its own scale the
        // second one was at 1920, over the first.
        let screens = [screen(0, 0, 1920, 1080), screen(1920, 0, 1920, 1080)];
        let rects = pixel_rects(&screens, &[Some((3840, 2160)), Some((1920, 1080))]);
        assert_eq!(rects, [(0, 0, 3840, 2160), (3840, 0, 1920, 1080)]);
        // The other way round: black between them.
        let rects = pixel_rects(&screens, &[Some((1920, 1080)), Some((3840, 2160))]);
        assert_eq!(rects, [(0, 0, 1920, 1080), (3840, 0, 3840, 2160)]);
        // Three, one below, one to the left, scales of 100, 125 and 150%.
        let screens = [screen(-1024, 0, 1024, 576), screen(0, 0, 1280, 720), screen(100, 720, 1280, 1024)];
        let rects = pixel_rects(&screens, &[Some((1280, 720)), Some((1920, 1080)), None]);
        assert_eq!(rects, [(-1536, 0, 1280, 720), (0, 0, 1920, 1080), (150, 1080, 1280, 1024)]);
        assert!(!overlap(&rects));
    }

    #[test]
    fn screens_of_one_scale_touch() {
        // 1366x768 at 125%: 1093x614, rounded differently across and down.
        let screens = [screen(0, 0, 1093, 614), screen(1093, 0, 1093, 614), screen(0, 614, 1093, 614)];
        let rects = pixel_rects(&screens, &[Some((1366, 768)); 3]);
        assert_eq!(rects, [(0, 0, 1366, 768), (1366, 0, 1366, 768), (0, 768, 1366, 768)]);
        // No stream yet: the logical sizes. No size at all: no division by zero.
        assert_eq!(pixel_rects(&screens[1..2], &[None]), [(1093, 0, 1093, 614)]);
        assert_eq!(pixel_rects(&[screen(5, 6, 0, 0)], &[]), [(5, 6, 0, 0)]);
    }

    #[test]
    fn pixel_sizes_known_from_the_last_session() {
        let last = [(at(1, 0, 0), (2560, 2048)), (at(2, 1280, 0), (1280, 1024))];
        let next = [at(8, 0, 0), at(9, 1280, 100)];
        assert_eq!(known_pixels(&next, &last), [Some((2560, 2048)), None], "the same place and size only");
    }

    #[test]
    fn a_session_that_never_starts_is_given_up() {
        let started = std::time::Instant::now();
        let limit = Duration::from_millis(50);
        let e = Session::spawn("stuck", limit, |ready, _, _| {
            std::thread::sleep(Duration::from_secs(3));
            drop(ready);
        });
        assert!(format!("{:#}", e.err().unwrap()).contains("no remote desktop session from stuck"));
        assert!(started.elapsed() < Duration::from_secs(2), "not waited for");
        let e = Session::spawn("ended", limit, |_, _, _| ()).err().unwrap();
        assert!(format!("{e:#}").contains("ended thread ended"));
    }

    #[test]
    fn private_files_written_whole() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nuvira-portal-write-{}", std::process::id()));
        let path = dir.join("token");
        let new = dir.join("token.new");
        write_private(&path, "one").unwrap();
        // Left by an agent stopped halfway, readable by others.
        std::fs::write(&new, "half").unwrap();
        write_private(&path, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!new.exists());
        // Not put in place (a folder is there): what was there stays, nothing left over.
        let folder = dir.join("folder");
        std::fs::create_dir_all(folder.join("x")).unwrap();
        assert!(write_private(&folder, "three").is_err());
        assert!(folder.join("x").exists() && !dir.join("folder.new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
