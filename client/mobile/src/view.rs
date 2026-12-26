//! The phone as a viewer: it connects to a computer by its ID through the server
//! (directly when the networks allow it, otherwise through the relay or its
//! WebSocket), gives the password, receives the screen and sends touches, keys and
//! text, as the desktop viewer does (`client/viewer/src/net`).
//!
//! The frames go to Swift as they come (VideoToolbox decodes them, in AVCC with the
//! parameter sets apart: [`crate::annexb::to_avcc`]); the rest as JSON events
//! ([`ViewEvent`]). The pointer is drawn into the picture by the computer (no
//! `Hello.cursor`). The session menu's commands come as JSON ([`Command`]): the
//! clipboard's text, quality, resolution, privacy mode, the computer's sound
//! (Opus datagrams decoded here, [`crate::sound`]), restart with the reconnection
//! afterwards, files both ways ([`crate::transfer`]). After a network loss the
//! session is reopened with the agent's token (`ResumeToken`, `Auth.resume`, as
//! the desktop viewer and the web page: docs/55-reconnection.md), also while the
//! app is away ([`Command::Away`]). Not here yet: the local network without the
//! server.

use std::ffi::c_void;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::{
    Auth, Connect, ControlMessage, Feedback, Hello, InputEvent, Ping, Role, VideoFrame, client_message,
    control_message::Msg, server_message,
};
use nuvira_transport::identity::Identity;
use nuvira_transport::signal::{self, DeviceInfo, TransportMode};
use nuvira_transport::{FramedRecv, FramedSend, p2p};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::annexb;
use crate::events::Sink;
use crate::sound::{AudioSink, Sound};
use crate::transfer::{self, Downloads};

/// The viewer's own device key (its own ID), apart from the share's: the share in
/// the extension stays registered while the app connects to a computer, as on the
/// desktop (`viewer.key` there too).
pub const KEY_FILE: &str = "viewer.key";

/// A connection lost (not ended by either side): the message key for the app.
pub const CONNECTION_LOST: &str = "@mobile.connection_lost";
/// A session that could not start, for a reason that is none of the known ones.
const SESSION_ERROR: &str = "@err.session_error";

/// How often the statistics go to the app.
const STATS_EVERY: Duration = Duration::from_secs(2);

/// After a restart asked from the menu (as the desktop viewer, `client/viewer`
/// RESTART_*): the first attempt after 20 s, then every 2 s for a minute, then
/// every 6 s, up to 10 minutes.
const RESTART_FIRST_TRY: Duration = Duration::from_secs(20);
const RESTART_QUICK: Duration = Duration::from_secs(60);
const RESTART_QUICK_RETRY: Duration = Duration::from_secs(2);
const RESTART_RETRY: Duration = Duration::from_secs(6);
const RESTART_WAIT: Duration = Duration::from_secs(10 * 60);
/// After the restart, a session that ends sooner than this is the restart still going
/// on (the desktop not up yet): connected again.
const RESTART_SETTLED: Duration = Duration::from_secs(30);

/// The computer did not come back after a restart: the message key for the app.
pub const RESTART_NOT_BACK: &str = "@mobile.restart_not_back";

/// After a network loss (as the desktop viewer's `Rejoin::Lost` and the web page's
/// LOST_MS): attempts to reopen the session with the agent's token for 2 minutes
/// (the agent keeps it as long from when it saw the loss), counted from the loss
/// or from the app's return to the front, whichever is later; while the app is
/// away there is no limit here (the app ends the session after its own 5 minutes).
/// A pause of 1 s before the first attempt, 2 s between attempts for the first
/// 20 s, then 6 s (a server lets an address ask 10 times a minute), 7 s after a
/// refusal for too many requests.
const LOST_WAIT: Duration = Duration::from_secs(120);
const LOST_FIRST_TRY: Duration = Duration::from_secs(1);
const LOST_FAST: Duration = Duration::from_secs(20);
const LOST_RETRY: Duration = Duration::from_secs(2);
const LOST_SLOW_RETRY: Duration = Duration::from_secs(6);
const RATE_LIMITED_RETRY: Duration = Duration::from_secs(7);

/// The agent still holds the lost session (it notices the loss after 10 s without
/// packets): asked again (`Hello.waits_while_closing`; older agents say busy).
const PREVIOUS_CLOSING: &str = "@agent.previous_closing";
/// While the session in progress there is closing (its viewer vanished, also this
/// phone a moment ago): asked again every second for up to 20 s (the agent ends
/// it within 10 s of its last packet), as the web page's CLOSING_MS.
const CLOSING_WAIT: Duration = Duration::from_secs(20);
const CLOSING_RETRY: Duration = Duration::from_secs(1);
/// The app was away for longer than it allows: a lost session is not reopened.
const BACKGROUND_ENDED: &str = "@mobile.background_ended";
const BUSY: &str = "@agent.busy";

/// What the viewer tells the app.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewEvent {
    /// Asking the server for the computer.
    Connecting,
    /// The person at the computer must accept, within `timeout_s` seconds.
    Pending { timeout_s: u32 },
    /// The computer asks for its two-factor code ([`View::give_code`]).
    CodeRequired,
    /// The session started: the screen of `agent` is coming.
    Connected {
        agent: String,
        os: String,
        direct: bool,
        width: u32,
        height: u32,
        /// It types text as it is ([`nuvira_proto::v1::Text`]); otherwise only keys.
        text: bool,
        /// Ctrl+Alt+Del can be sent (Windows).
        secure_attention: bool,
        /// What the session menu can offer (the agent's Hello): restart with the
        /// reconnection, privacy mode, its sound, adapting its resolution, files,
        /// the paste after the clipboard's text.
        restart: bool,
        privacy: bool,
        audio: bool,
        resolution: bool,
        files: bool,
        paste: bool,
    },
    /// What the person at the computer or the server's rules allow now.
    Permissions { input: bool, clipboard: bool, files: bool, resolution: bool, audio: bool },
    /// Text copied on the computer.
    Clipboard { text: String },
    /// The other people signed in there, for the restart's confirmation.
    RestartUsers { others: Vec<String> },
    /// The answer to the restart: `reconnect` when the session comes back by itself.
    Restart { ok: bool, error: String, reconnect: bool },
    /// The computer is restarting: the session connects again by itself (attempts
    /// for `seconds` more).
    Restarting { seconds: u32 },
    /// The answer to a resolution asked (`error`: a message key or a text).
    Resolution { width: u32, height: u32, adapted: bool, error: String },
    /// Privacy mode now (`error`, `warning`: message keys).
    Privacy { on: bool, error: String, warning: String },
    /// A folder of the computer listed (`error` when it could not be).
    Folder { id: u32, path: String, error: String, entries: Vec<Entry> },
    /// A transfer going on: bytes done out of `total`.
    Transfer { id: u32, done: u64, total: u64 },
    /// A transfer ended: where it went (download: the file here; upload: the
    /// folder there, a message key) or why not.
    TransferDone { id: u32, ok: bool, message: String },
    /// The size of the picture changed (another screen, another resolution).
    Format { width: u32, height: u32 },
    /// The computer's screens; `current` is the one shown (65535: all of them).
    Displays { displays: Vec<Display>, current: u32 },
    /// A chat message from the person at the computer.
    Chat { text: String },
    /// Frames per second, kilobits per second, round trip and capture-to-arrival
    /// time of the last seconds.
    Stats { fps: f32, kbps: u32, rtt_ms: u32, latency_ms: u32 },
    /// The connection was lost: the session is being reopened with the agent's
    /// token (a `Connected` follows when it is back, an `Ended` otherwise).
    Reconnecting,
    /// The session ended (`reason`: a message key starting with '@', a text, or
    /// empty when the phone ended it).
    Ended { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub modified: i64,
}

/// What the session menu asks for, as JSON from the app (`nuvira_view_command`).
/// Its `Debug` is what the log shows: never the clipboard's text nor the paths.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    /// Text to the computer's clipboard; `paste`: pasted there too.
    Clipboard { text: String, #[serde(default)] paste: bool },
    /// "sharp", "balanced" or "fast" (Hello.quality as the desktop viewer's menu).
    Quality { quality: String },
    /// The computer's screen at this size; 0 x 0: its own again.
    Resolution { width: u32, height: u32 },
    Privacy { on: bool },
    /// The computer's sound on the phone.
    Audio { on: bool },
    /// Who else is signed in there ([`ViewEvent::RestartUsers`] answers).
    RestartCheck,
    Restart,
    /// A folder of the computer ("": its drives and known folders).
    List { id: u32, path: String },
    /// A file of the computer into the file `to` here.
    Download { id: u32, path: String, to: String },
    /// The file `path` here into the computer's Downloads folder as `name`.
    Upload { id: u32, path: String, name: String },
    /// The app went to the background (`true`) or came back to the front: a lost
    /// session is reopened while away, for at most `limit_s` seconds from leaving
    /// (0: no limit here), and at once on return.
    Away {
        on: bool,
        #[serde(default)]
        limit_s: u32,
    },
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::Clipboard { text, paste } => {
                write!(f, "clipboard, {} characters, paste {paste}", text.chars().count())
            }
            Command::Quality { quality } => write!(f, "quality, {} characters", quality.len()),
            Command::Resolution { width, height } => write!(f, "resolution {width}x{height}"),
            Command::Privacy { on } => write!(f, "privacy {on}"),
            Command::Audio { on } => write!(f, "audio {on}"),
            Command::RestartCheck => f.write_str("restart_check"),
            Command::Restart => f.write_str("restart"),
            Command::List { id, .. } => write!(f, "list {id}"),
            Command::Download { id, .. } => write!(f, "download {id}"),
            Command::Upload { id, .. } => write!(f, "upload {id}"),
            Command::Away { on, limit_s } => write!(f, "away {on}, limit {limit_s} s"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Display {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// The C callback that receives the frames: `data` (AVCC, 4-byte lengths), and
/// the SPS and PPS when the frame brings them (NULL and 0 otherwise). The buffers
/// live only during the call.
pub type FrameCallback =
    extern "C" fn(*mut c_void, *const u8, usize, *const u8, usize, *const u8, usize, bool);

#[derive(Clone, Copy)]
pub struct FrameSink {
    callback: Option<FrameCallback>,
    context: *mut c_void,
}

// SAFETY: as `Sink`: the Swift side lets the callback run on any thread with this
// context until the view is stopped (nuvira_mobile.h).
unsafe impl Send for FrameSink {}
unsafe impl Sync for FrameSink {}

impl FrameSink {
    pub fn new(callback: Option<FrameCallback>, context: *mut c_void) -> Self {
        FrameSink { callback, context }
    }

    pub fn none() -> Self {
        FrameSink { callback: None, context: std::ptr::null_mut() }
    }

    fn deliver(&self, frame: &annexb::Avcc, keyframe: bool) {
        let Some(callback) = self.callback else { return };
        let part = |p: &Option<Vec<u8>>| p.as_ref().map_or((std::ptr::null(), 0), |p| (p.as_ptr(), p.len()));
        let ((sps, sps_len), (pps, pps_len)) = (part(&frame.sps), part(&frame.pps));
        callback(self.context, frame.data.as_ptr(), frame.data.len(), sps, sps_len, pps, pps_len, keyframe);
    }
}

/// A session of this phone with a computer.
pub struct View {
    sink: Mutex<Option<Sink>>,
    input: mpsc::UnboundedSender<InputEvent>,
    control: mpsc::UnboundedSender<Msg>,
    commands: mpsc::UnboundedSender<Command>,
    /// Waiting for the two-factor code ([`ViewEvent::CodeRequired`]).
    code: Mutex<Option<oneshot::Sender<String>>>,
    /// The computer's sound, decoded, to the app (set by it; none: not played).
    pub(crate) audio: Mutex<Option<AudioSink>>,
    /// The computer is restarting and comes back by itself: the end of the
    /// connection is not the end of the session.
    restarting: AtomicBool,
    /// The app is in the background ([`Command::Away`]).
    away: watch::Sender<bool>,
    /// When the app last came back to the front.
    back: Mutex<Option<Instant>>,
    /// Away since then for longer than the app allows: a lost session is not reopened.
    away_until: Mutex<Option<Instant>>,
    /// The agent's token for reopening the session after a network loss
    /// (`ResumeToken`); never logged.
    resume_token: Mutex<Option<String>>,
    /// The files going and coming, on tasks of their own ([`View::end_transfers`]).
    transfers: Mutex<JoinSet<()>>,
    pub stop: watch::Sender<bool>,
}

/// The other ends of the [`View`]'s channels, for [`run`].
pub struct Channels {
    input: mpsc::UnboundedReceiver<InputEvent>,
    control: mpsc::UnboundedReceiver<Msg>,
    commands: mpsc::UnboundedReceiver<Command>,
}

impl View {
    pub fn new(sink: Sink) -> (Arc<View>, Channels) {
        let (input, input_rx) = mpsc::unbounded_channel();
        let (control, control_rx) = mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let view = View {
            sink: Mutex::new(Some(sink)),
            input,
            control,
            commands,
            code: Mutex::new(None),
            audio: Mutex::new(None),
            restarting: AtomicBool::new(false),
            away: watch::channel(false).0,
            back: Mutex::new(None),
            away_until: Mutex::new(None),
            resume_token: Mutex::new(None),
            transfers: Mutex::new(JoinSet::new()),
            stop: watch::channel(false).0,
        };
        (Arc::new(view), Channels { input: input_rx, control: control_rx, commands: commands_rx })
    }

    /// Tells the app, unless the view was closed. The lock is held during the
    /// callback, so [`View::close`] returns only when none is running.
    pub(crate) fn emit(&self, event: ViewEvent) {
        if let Some(sink) = self.sink.lock().expect("sink").as_ref() {
            sink.send(event);
        }
    }

    /// No more events after this returns.
    pub fn close(&self) {
        self.sink.lock().expect("sink").take();
    }

    /// Runs a file's transfer on a task of its own, ended with the view.
    pub(crate) fn spawn_transfer(&self, transfer: impl Future<Output = ()> + Send + 'static) {
        let mut transfers = self.transfers.lock().expect("transfers");
        // Those already ended are forgotten here: nobody else waits for them.
        while transfers.try_join_next().is_some() {}
        transfers.spawn(transfer);
    }

    /// Cuts short the transfers still going and waits for them.
    pub async fn end_transfers(&self) {
        let mut transfers = std::mem::take(&mut *self.transfers.lock().expect("transfers"));
        transfers.shutdown().await;
    }

    /// A command of the session menu (JSON, [`Command`]); unknown ones are logged,
    /// without what they hold (it may be the clipboard's text; serde's error quotes it).
    pub fn command(&self, json: &str) {
        match serde_json::from_str::<Command>(json) {
            Ok(Command::Away { on, limit_s }) => self.set_away(on, limit_s),
            Ok(command) => {
                let _ = self.commands.send(command);
            }
            Err(e) => warn!("command not understood: {:?} error, {} bytes", e.classify(), json.len()),
        }
    }

    /// The app went to the background or came back ([`Command::Away`]).
    pub fn set_away(&self, on: bool, limit_s: u32) {
        info!(away = on, limit_s, "app");
        if !on {
            *self.back.lock().expect("back") = Some(Instant::now());
        }
        *self.away_until.lock().expect("away") =
            (on && limit_s > 0).then(|| Instant::now() + Duration::from_secs(limit_s.into()));
        self.away.send_replace(on);
    }

    /// Away for longer than the app allows ([`Command::Away`] `limit_s`).
    fn away_too_long(&self) -> bool {
        *self.away.borrow() && self.away_until.lock().expect("away").is_some_and(|until| Instant::now() >= until)
    }

    /// Where the computer's sound goes (none: nowhere).
    pub fn set_audio(&self, sink: Option<AudioSink>) {
        *self.audio.lock().expect("audio") = sink;
    }

    /// Touches and keys: dropped until the session starts.
    pub fn input(&self, event: nuvira_proto::v1::input_event::Event) {
        let _ = self.input.send(InputEvent { event: Some(event) });
    }

    pub fn control(&self, msg: Msg) {
        let _ = self.control.send(msg);
    }

    /// The two-factor code the computer asked for; empty: the person gave up.
    pub fn give_code(&self, code: String) {
        if let Some(tx) = self.code.lock().expect("code").take() {
            let _ = tx.send(code);
        }
    }
}

/// Where to connect and as whom.
pub struct Request {
    /// Empty: NuviraHub's public server.
    pub server: String,
    pub device_name: String,
    /// The computer's ID (or alias).
    pub target: String,
    pub password: String,
    /// The address book sign-in (NuviraHub Pro), empty without one: the server's
    /// rules and session log name the account, as with the desktop viewer.
    pub account_token: String,
}

/// The session from the request to its end; the end always comes as
/// [`ViewEvent::Ended`], last.
pub async fn run(view: Arc<View>, request: Request, channels: Channels, frames: FrameSink) {
    let reason = match session(&view, request, channels, frames).await {
        Ok(reason) => reason,
        Err(e) => match e.downcast_ref::<Denied>() {
            Some(Denied(reason)) => reason.clone(),
            None => {
                warn!("session: {e:#}");
                crate::server::reason(&e, SESSION_ERROR)
            }
        },
    };
    info!(reason, "session ended");
    view.emit(ViewEvent::Ended { reason });
}

/// Refused by the server or the computer: its reason as it is (a message key).
#[derive(Debug)]
struct Denied(String);

impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Denied {}

async fn session(
    view: &Arc<View>,
    request: Request,
    mut channels: Channels,
    frames: FrameSink,
) -> Result<String> {
    let mut stop = view.stop.subscribe();
    view.emit(ViewEvent::Connecting);
    // Waiting for the computer to come back after a restart: since when.
    let mut restart: Option<Instant> = None;
    // Reopening the session lost with the network, with the agent's token: since
    // when the loss, and the token (the same one for every attempt: the agent
    // spends it only once the reopened session has its picture).
    let mut lost: Option<(Instant, String)> = None;
    // The agent said the session in progress there is closing: since when.
    let mut closing: Option<Instant> = None;
    loop {
        let opened = tokio::select! {
            r = open(&request) => r,
            () = stopped(&mut stop) => return Ok(String::new()),
        };
        let (conn, direct) = match (opened, restart, &lost) {
            (Ok(opened), _, _) => opened,
            // Not back yet (offline, starting): tried again until the end of the wait.
            (Err(e), Some(since), _) => {
                if !wait_restart(since, &e, &mut stop).await? {
                    return Ok(String::new());
                }
                continue;
            }
            // Reopening: the server or this phone's network not back yet, the agent
            // still holding the lost session; every failure but a refusal.
            (Err(e), None, Some((since, _))) => {
                let reason = crate::server::reason(&e, CONNECTION_LOST);
                if !reopen_retryable(&reason) {
                    info!(reason, "not reopened");
                    return Err(e);
                }
                if !wait_lost(view, *since, &reason, &mut stop).await? {
                    return Ok(String::new());
                }
                continue;
            }
            (Err(e), None, None) => {
                if crate::server::reason(&e, SESSION_ERROR) == PREVIOUS_CLOSING
                    && wait_closing(&mut closing, &mut stop).await
                {
                    continue;
                }
                return Err(e);
            }
        };
        let began = Instant::now();
        let reached = AtomicBool::new(false);
        let reopen = lost.as_ref().map(|(_, token)| token.as_str());
        let ended = tokio::select! {
            r = connected(view, &conn, direct, &request, &mut channels, frames, Attempt { reopen, reached: &reached }) => r,
            () = stopped(&mut stop) => {
                close(&conn).await;
                return Ok(String::new());
            }
        };
        if view.restarting.swap(false, Ordering::Relaxed) {
            // The computer restarts: this connection ends, the session waits for it.
            close(&conn).await;
            info!("the computer restarts: connecting again in {}s", RESTART_FIRST_TRY.as_secs());
            view.emit(ViewEvent::Restarting { seconds: RESTART_WAIT.as_secs() as u32 });
            restart = Some(Instant::now());
            tokio::select! {
                () = tokio::time::sleep(RESTART_FIRST_TRY) => continue,
                () = stopped(&mut stop) => return Ok(String::new()),
            }
        }
        // Right after the restart the agent may take the session before the desktop is
        // up and end it (seen on KDE: "$DISPLAY not set", 2026-12-22), or refuse it: in
        // its first seconds that is the restart still going on, tried again.
        if let Some(since) = restart
            && began.elapsed() < RESTART_SETTLED
        {
            close(&conn).await;
            let error = match &ended {
                Err(e) => anyhow::anyhow!("{e:#}"),
                Ok(()) => anyhow::anyhow!("the session ended at once"),
            };
            view.emit(ViewEvent::Restarting { seconds: RESTART_WAIT.saturating_sub(since.elapsed()).as_secs() as u32 });
            if !wait_restart(since, &error, &mut stop).await? {
                return Ok(String::new());
            }
            continue;
        }
        if reached.load(Ordering::Relaxed) && lost.take().is_some() {
            info!("the lost session is back");
        }
        if let Err(e) = &ended
            && let Some(Denied(reason)) = e.downcast_ref::<Denied>()
        {
            close(&conn).await;
            if let Some((since, _)) = &lost
                && reopen_retryable_answer(reason)
            {
                if !wait_lost(view, *since, reason, &mut stop).await? {
                    return Ok(String::new());
                }
                continue;
            }
            if lost.is_none() && reason == PREVIOUS_CLOSING && wait_closing(&mut closing, &mut stop).await {
                continue;
            }
            // Refused (password, code, too late for the token): the computer's reason.
            return ended.map(|()| String::new());
        }
        // A channel ended: the computer closed the connection (its reason may come a
        // moment after the channels ended), or the network was lost.
        let closed = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
        let reason = match closed {
            Ok(closed) => close_reason(&closed),
            Err(_) => {
                match &ended {
                    // Lost while it ran: the network, not the server's address. Not
                    // closed from here: the agent must see a loss, not an end, to
                    // keep the session for its token.
                    Err(e) => {
                        info!("session: {e:#}");
                        let reason = crate::server::reason(e, CONNECTION_LOST);
                        if reason.starts_with("@net.") { CONNECTION_LOST.to_string() } else { reason }
                    }
                    Ok(()) => {
                        close(&conn).await;
                        String::new()
                    }
                }
            }
        };
        if reason == PREVIOUS_CLOSING && lost.is_none() {
            drop(conn);
            if wait_closing(&mut closing, &mut stop).await {
                continue;
            }
            return Ok(reason);
        }
        if reason != CONNECTION_LOST {
            if let Some((since, _)) = &lost
                && reopen_retryable_answer(&reason)
            {
                drop(conn);
                if !wait_lost(view, *since, &reason, &mut stop).await? {
                    return Ok(String::new());
                }
                continue;
            }
            close(&conn).await;
            return Ok(reason);
        }
        drop(conn);
        // Lost: reopened with the agent's token, the person at the PC not asked
        // again (an agent without tokens: the session ends, as before).
        let first = lost.is_none();
        if view.away_too_long() {
            info!("connection lost after the time allowed away: not reopened");
            return Ok(BACKGROUND_ENDED.into());
        }
        if first {
            // A new loss (not an attempt that failed): the token of the session.
            let Some(token) = view.resume_token.lock().expect("token").take() else { return Ok(reason) };
            info!("connection lost: reopening the session with the agent's token");
            view.emit(ViewEvent::Reconnecting);
            lost = Some((Instant::now(), token));
        }
        let since = lost.as_ref().map_or_else(Instant::now, |(since, _)| *since);
        if first {
            tokio::select! {
                () = tokio::time::sleep(LOST_FIRST_TRY) => {}
                () = stopped(&mut stop) => return Ok(String::new()),
            }
        } else if !wait_lost(view, since, &reason, &mut stop).await? {
            return Ok(String::new());
        }
    }
}

/// The session in progress there is closing: true after the pause when it is worth
/// asking again ([`CLOSING_WAIT`] from the first answer), false when stopped or too late.
async fn wait_closing(closing: &mut Option<Instant>, stop: &mut watch::Receiver<bool>) -> bool {
    let since = *closing.get_or_insert_with(Instant::now);
    if since.elapsed() >= CLOSING_WAIT {
        warn!("the session in progress on the computer did not close in time");
        return false;
    }
    info!("the session in progress on the computer is closing: asking again");
    tokio::select! {
        () = tokio::time::sleep(CLOSING_RETRY) => true,
        () = stopped(stop) => false,
    }
}

/// While reopening a lost session: whether a failure to reach the computer is
/// worth another attempt (as the web page's `resumeRetryable`): the server or the
/// phone's network not back, the computer not on the server for a moment, the
/// agent still holding the lost session; not the agent's refusals.
fn reopen_retryable(reason: &str) -> bool {
    !reason.starts_with("@agent.") || reopen_retryable_answer(reason)
}

/// The agent's answers to a reopen that another attempt can mend.
fn reopen_retryable_answer(reason: &str) -> bool {
    reason == PREVIOUS_CLOSING || reason == BUSY || reason == CONNECTION_LOST
}

/// After a failed attempt to reopen a lost session: the pause before the next one
/// (false: stopped meanwhile), or the end when the time ran out ([`LOST_WAIT`]).
/// Back to the front, the app wakes it at once.
async fn wait_lost(view: &View, since: Instant, reason: &str, stop: &mut watch::Receiver<bool>) -> Result<bool> {
    if view.away_too_long() {
        info!("away for longer than the app allows: the lost session is not reopened");
        return Err(Denied(BACKGROUND_ENDED.into()).into());
    }
    let mut away = view.away.subscribe();
    let back = *view.back.lock().expect("back");
    let from = back.map_or(since, |b| b.max(since));
    if !*away.borrow() && from.elapsed() >= LOST_WAIT {
        warn!(reason, "the lost session was not reopened in time");
        return Err(Denied(CONNECTION_LOST.into()).into());
    }
    let mut pause = if since.elapsed() < LOST_FAST { LOST_RETRY } else { LOST_SLOW_RETRY };
    if reason.contains("rate_limited") || reason.to_ascii_lowercase().contains("too many requests") {
        pause = pause.max(RATE_LIMITED_RETRY);
    }
    info!(reason, seconds = since.elapsed().as_secs(), "lost session not reopened yet");
    let was_away = *away.borrow_and_update();
    Ok(tokio::select! {
        () = tokio::time::sleep(pause) => true,
        // Back in front: tried at once.
        _ = away.wait_for(|a| was_away && !*a) => true,
        () = stopped(stop) => false,
    })
}

/// After a failed attempt while the computer restarts: the pause before the next
/// one (false: stopped meanwhile), or the end when it did not come back in time.
async fn wait_restart(since: Instant, error: &anyhow::Error, stop: &mut watch::Receiver<bool>) -> Result<bool> {
    let waited = since.elapsed();
    if waited >= RESTART_WAIT {
        warn!("not back after the restart: {error:#}");
        return Err(Denied(RESTART_NOT_BACK.into()).into());
    }
    info!("not back after the restart yet ({}s): {error:#}", waited.as_secs());
    let pause = if waited < RESTART_QUICK { RESTART_QUICK_RETRY } else { RESTART_RETRY };
    Ok(tokio::select! {
        () = tokio::time::sleep(pause) => true,
        () = stopped(stop) => false,
    })
}

/// Waits for the stop (the guard of `wait_for` is not kept: it is not `Send`).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// Why the computer's side closed the connection: its message key ("@..."), none
/// for a normal end (code 0), a lost connection otherwise (as the web client).
fn close_reason(closed: &quinn::ConnectionError) -> String {
    match closed {
        quinn::ConnectionError::ApplicationClosed(close) => {
            let reason = String::from_utf8_lossy(&close.reason);
            if reason.starts_with('@') {
                reason.into_owned()
            } else if close.error_code == 0u32.into() {
                String::new()
            } else {
                CONNECTION_LOST.to_string()
            }
        }
        quinn::ConnectionError::LocallyClosed => String::new(),
        _ => CONNECTION_LOST.to_string(),
    }
}

/// Closes the connection and gives the close message time to leave: without it the
/// computer would notice only at the timeout and stay "busy" in the meantime.
async fn close(conn: &nuvira_transport::Connection) {
    conn.close(0u32.into(), b"end of session");
    let _ = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// To the computer through the server: registration with the viewer's key, the
/// request, then the direct path or the relay, whichever comes first.
async fn open(request: &Request) -> Result<(nuvira_transport::Connection, bool)> {
    let server_name = signal::server_or_public(&request.server).to_string();
    let server = crate::share::resolve(&server_name).await?;
    let path = nuvira_transport::identity::data_dir().join(KEY_FILE);
    let identity = tokio::task::spawn_blocking(move || Identity::load_or_create(&path)).await??;
    let expected = signal::known_server::get(&server_name);
    let ws_url = nuvira_transport::ws::default_url(&server_name, server);
    // It receives no connections: it may run while the share is registered.
    let device = DeviceInfo { name: &request.device_name, reachable: false, alias: None };
    let mut sig =
        signal::connect_auto(server, &ws_url, TransportMode::Auto, expected, &identity, &device).await?;
    if expected.is_none() {
        signal::known_server::remember(&server_name, &sig.server_fingerprint)?;
    }
    let target = signal::target(&request.target);
    info!(id = sig.device_id, "registered on {server_name}; requesting {target}");
    sig.tx
        .send(client_message::Msg::Connect(Connect {
            device_id: target,
            account_token: request.account_token.clone(),
        }))
        .await?;
    let route = loop {
        match sig.rx.recv().await? {
            Some(server_message::Msg::Route(r)) if r.role() == Role::Viewer => break r,
            Some(server_message::Msg::Error(e)) => return Err(Denied(e.message).into()),
            Some(_) => {}
            None => bail!("nuvira-server closed the connection"),
        }
    };
    let route = p2p::Route {
        relay: server,
        transport: sig.transport.clone(),
        token: route.relay_token.as_slice().try_into().context("invalid relay token")?,
        peer_public_key: route.peer_public_key.as_slice().try_into().context("invalid agent key")?,
        role: p2p::Role::Viewer,
        relay_alt: match sig.transport {
            nuvira_transport::ServerTransport::Udp => {
                nuvira_transport::other_family(&server_name, server).await
            }
            nuvira_transport::ServerTransport::WebSocket(_) => None,
        },
    };
    // The server did its part: from here on it is the way to the computer.
    let (conn, path) = p2p::viewer_connect(&identity, &route).await.context("@server.unreachable")?;
    info!(?path, remote = %p2p::canonical(conn.remote_address()), "path");
    Ok((conn, path == p2p::Path::Direct))
}

fn control(msg: Msg) -> ControlMessage {
    ControlMessage { msg: Some(msg) }
}

/// The numbers of the session, shared by its loops.
#[derive(Default)]
struct Numbers {
    frames: AtomicU64,
    bytes: AtomicU64,
    rtt_us: AtomicU64,
    /// The last median capture-to-arrival time sent as feedback.
    latency_ms: AtomicU32,
    /// The best round trip seen and the computer's clock minus this one's (µs).
    clock: Mutex<Option<(u64, i64)>>,
    /// Capture-to-arrival and network times (ms) since the last feedback.
    window: Mutex<(Vec<u32>, Vec<u32>)>,
}

/// One connection of the session: `reopen`, the agent's token when it reopens a
/// session lost with the network; `reached` set once the picture's format came.
struct Attempt<'a> {
    reopen: Option<&'a str>,
    reached: &'a AtomicBool,
}

/// From the connection to its end: introductions, password, then the screen, the
/// input and the control channel until one of them ends.
async fn connected(
    view: &Arc<View>,
    conn: &nuvira_transport::Connection,
    direct: bool,
    request: &Request,
    channels: &mut Channels,
    frames: FrameSink,
    attempt: Attempt<'_>,
) -> Result<()> {
    let Attempt { reopen, reached } = attempt;
    let Channels { input: input_rx, control: control_rx, commands: commands_rx } = channels;
    let (send, recv) = conn.open_bi().await?;
    let (mut ctrl_tx, mut ctrl_rx) = (FramedSend::new(send), FramedRecv::new(recv));
    ctrl_tx
        .send(&control(Msg::Hello(Hello {
            protocol_version: nuvira_proto::PROTOCOL_VERSION,
            device_name: request.device_name.clone(),
            // "ios" or "android" (the computer's session log shows it).
            os: std::env::consts::OS.into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            // The phone asks for the code itself (CodeRequired).
            two_factor: true,
            // The end by the person at the PC comes as "@agent.ended_at_computer".
            end_reason: true,
            // The computer's sound as datagrams, played by the app.
            audio: conn.max_datagram_size().is_some(),
            // A token for reopening the session after a network loss (ResumeToken).
            auto_reconnect: true,
            // The agent still holding a session of this phone lost a moment ago says
            // so ("@agent.previous_closing") instead of joining it as a guest.
            waits_while_closing: true,
            // A reopen after a loss: refused when the person at the PC ended that
            // session meanwhile ("@agent.ended_at_computer").
            reopen: reopen.is_some(),
            ..Default::default()
        })))
        .await?;
    let Some(ControlMessage { msg: Some(Msg::Hello(agent)) }) = ctrl_rx.recv().await? else {
        bail!("the computer did not introduce itself");
    };
    if agent.password_required {
        let password = request.password.clone();
        if password.is_empty() {
            return Err(Denied("@viewer.password_required".into()).into());
        }
        let auth = Auth { password, resume: reopen.unwrap_or_default().to_string(), ..Default::default() };
        ctrl_tx.send(&control(Msg::Auth(auth.clone()))).await?;
        let mut answer = ctrl_rx.recv().await?;
        if let Some(ControlMessage { msg: Some(Msg::CodeRequired(_)) }) = answer {
            info!("the computer asks for the two-factor code");
            let (tx, rx) = oneshot::channel();
            *view.code.lock().expect("code") = Some(tx);
            view.emit(ViewEvent::CodeRequired);
            let code = rx.await.unwrap_or_default();
            if code.is_empty() {
                return Err(Denied("@viewer.code_cancelled".into()).into());
            }
            ctrl_tx.send(&control(Msg::Auth(Auth { code, ..auth }))).await?;
            answer = ctrl_rx.recv().await?;
        }
        if let Some(ControlMessage { msg: Some(Msg::ConfirmationPending(p)) }) = answer {
            info!("waiting for the person at the computer to accept");
            view.emit(ViewEvent::Pending { timeout_s: p.timeout_s });
            answer = ctrl_rx.recv().await?;
        }
        match answer {
            Some(ControlMessage { msg: Some(Msg::AuthResult(r)) }) if r.ok => {}
            Some(ControlMessage { msg: Some(Msg::AuthResult(r)) }) => return Err(Denied(r.message).into()),
            _ => bail!("no answer to the password"),
        }
    }
    let format = loop {
        match ctrl_rx.recv().await? {
            Some(ControlMessage { msg: Some(Msg::VideoFormat(format)) }) => break format,
            Some(ControlMessage { msg: Some(Msg::ResumeToken(r)) }) => keep_token(view, r),
            _ => bail!("missing video format"),
        }
    };
    reached.store(true, Ordering::Relaxed);
    info!(
        agent = agent.device_name,
        os = agent.os,
        w = format.width,
        h = format.height,
        direct,
        restart = agent.restart,
        privacy = agent.privacy_mode,
        audio = agent.audio,
        resolution = agent.resolution,
        files = agent.file_manager,
        "connected"
    );
    view.emit(ViewEvent::Connected {
        agent: agent.device_name.clone(),
        os: agent.os.clone(),
        direct,
        width: format.width,
        height: format.height,
        text: agent.text,
        // Older agents send no system: they are all Windows. A Windows agent not
        // started by the service says it cannot.
        secure_attention: (agent.os.is_empty() || agent.os == "windows") && !agent.no_secure_attention,
        restart: agent.restart,
        privacy: agent.privacy_mode,
        audio: agent.audio,
        resolution: agent.resolution,
        files: agent.file_manager,
        paste: agent.paste,
    });
    let mut input_tx = FramedSend::new(conn.open_uni().await?);
    // An empty event: the computer sees the stream only with its first bytes.
    input_tx.send(&InputEvent::default()).await?;
    let mut video_rx = FramedRecv::new(conn.accept_uni().await?);
    // Touches and commands made before the session started are not sent late.
    while input_rx.try_recv().is_ok() {}
    while commands_rx.try_recv().is_ok() {}

    let numbers = Numbers::default();
    let video = async {
        loop {
            let Some(frame) = video_rx.recv::<VideoFrame>().await? else { bail!("the video ended") };
            numbers.frames.fetch_add(1, Ordering::Relaxed);
            numbers.bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
            measure(&numbers, &frame);
            frames.deliver(&annexb::to_avcc(&frame.data), frame.keyframe);
        }
    };
    let input = async {
        while let Some(event) = input_rx.recv().await {
            input_tx.send(&event).await?;
        }
        anyhow::Ok(())
    };
    // Files of the computer asked for: where each one goes here.
    let downloads = Downloads::default();
    // After the video one, the computer's unidirectional streams carry the files
    // downloaded (and clipboard images, printed documents: not taken here).
    let streams = transfer::accept_downloads(view.clone(), conn.clone(), downloads.clone());
    // The computer's sound: Opus in datagrams (no video comes that way here).
    let sound = async {
        if !agent.audio {
            return std::future::pending::<Result<()>>().await;
        }
        let mut sound = Sound::new()?;
        loop {
            let datagram = conn.read_datagram().await?;
            sound.datagram(&datagram, view);
        }
    };
    // Files sent to the computer's Downloads (no transfer id there): by name.
    let mut uploads: HashMap<String, Vec<u32>> = HashMap::new();
    let control_loop = async {
        let mut ping = tokio::time::interval(Duration::from_secs(1));
        let mut stats = tokio::time::interval(STATS_EVERY);
        stats.tick().await;
        let mut last = (Instant::now(), 0u64, 0u64);
        let mut feedback_since = Instant::now();
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    ctrl_tx.send(&control(Msg::Ping(Ping { sent_us: nuvira_proto::now_us() }))).await?;
                    if feedback_since.elapsed() >= Duration::from_millis(250)
                        && let Some(f) = feedback(&numbers, feedback_since.elapsed())
                    {
                        feedback_since = Instant::now();
                        ctrl_tx.send(&control(Msg::Feedback(f))).await?;
                    }
                }
                _ = stats.tick() => {
                    let (frames, bytes) =
                        (numbers.frames.load(Ordering::Relaxed), numbers.bytes.load(Ordering::Relaxed));
                    let secs = last.0.elapsed().as_secs_f32().max(0.001);
                    let event = ViewEvent::Stats {
                        fps: (frames - last.1) as f32 / secs,
                        kbps: ((bytes - last.2) as f32 * 8.0 / 1000.0 / secs) as u32,
                        rtt_ms: (numbers.rtt_us.load(Ordering::Relaxed) / 1000) as u32,
                        latency_ms: numbers.latency_ms.load(Ordering::Relaxed),
                    };
                    tracing::debug!(?event, "stats");
                    view.emit(event);
                    last = (Instant::now(), frames, bytes);
                }
                msg = control_rx.recv() => match msg {
                    Some(msg) => ctrl_tx.send(&control(msg)).await?,
                    None => return anyhow::Ok(()),
                },
                command = commands_rx.recv() => match command {
                    Some(command) => {
                        if let Some(msg) = command_message(view, conn, &agent, &downloads, &mut uploads, command) {
                            ctrl_tx.send(&control(msg)).await?;
                        }
                    }
                    None => return anyhow::Ok(()),
                },
                msg = ctrl_rx.recv::<ControlMessage>() => match msg? {
                    Some(ControlMessage { msg: Some(Msg::ResumeToken(r)) }) => keep_token(view, r),
                    Some(ControlMessage { msg: Some(msg) }) => agent_message(view, &numbers, &downloads, &mut uploads, msg),
                    Some(_) => {}
                    None => bail!("the control channel ended"),
                },
            }
        }
    };
    let started = Instant::now();
    let result = tokio::select! {
        r = video => r,
        r = input => r,
        r = control_loop => r,
        r = streams => r,
        r = sound => r,
    };
    let frames = numbers.frames.load(Ordering::Relaxed);
    let secs = started.elapsed().as_secs_f32().max(0.001);
    info!(
        frames,
        seconds = secs as u32,
        fps = frames as f32 / secs,
        mbytes = numbers.bytes.load(Ordering::Relaxed) / 1_000_000,
        "session numbers"
    );
    result
}

/// The agent's token for reopening this session after a loss (never logged).
fn keep_token(view: &View, token: nuvira_proto::v1::ResumeToken) {
    if token.token.is_empty() {
        return;
    }
    info!(valid_s = token.valid_s, "reconnection token received");
    *view.resume_token.lock().expect("token") = Some(token.token);
}

/// A command of the menu: the control message it makes, or its work started
/// apart (files).
fn command_message(
    view: &Arc<View>,
    conn: &nuvira_transport::Connection,
    agent: &Hello,
    downloads: &Downloads,
    uploads: &mut HashMap<String, Vec<u32>>,
    command: Command,
) -> Option<Msg> {
    use nuvira_proto::v1::{
        Clipboard, FsDownload, FsRequest, Paste, Quality, Restart, RestartCheck, SetAudio, SetPrivacy, SetQuality,
        SetResolution, fs_request,
    };
    info!(?command, "menu");
    match command {
        Command::Clipboard { text, paste } => {
            let paste = if paste && agent.paste { Paste::Shortcut } else { Paste::None };
            Some(Msg::Clipboard(Clipboard { text, paste: paste as i32 }))
        }
        Command::Quality { quality } => {
            let quality = match quality.as_str() {
                "sharp" => Quality::Sharp,
                "fast" => Quality::Fast,
                _ => Quality::Balanced,
            };
            Some(Msg::SetQuality(SetQuality { quality: quality as i32 }))
        }
        Command::Resolution { width, height } => Some(Msg::SetResolution(SetResolution { width, height })),
        Command::Privacy { on } => Some(Msg::SetPrivacy(SetPrivacy { on })),
        Command::Audio { on } => Some(Msg::SetAudio(SetAudio { on })),
        Command::RestartCheck if agent.restart_users => Some(Msg::RestartCheck(RestartCheck {})),
        Command::RestartCheck => {
            view.emit(ViewEvent::RestartUsers { others: Vec::new() });
            None
        }
        Command::Restart => Some(Msg::Restart(Restart { safe_mode: false })),
        Command::List { id, path } => Some(Msg::FsRequest(FsRequest { id, op: Some(fs_request::Op::List(path)) })),
        Command::Download { id, path, to } => {
            downloads.insert(id, to.into());
            Some(Msg::FsRequest(FsRequest { id, op: Some(fs_request::Op::Download(FsDownload { path, offset: 0 })) }))
        }
        // Taken by [`View::command`] itself.
        Command::Away { .. } => None,
        Command::Upload { id, path, name } => {
            uploads.entry(name.clone()).or_default().push(id);
            view.spawn_transfer(transfer::upload(view.clone(), conn.clone(), id, path.into(), name));
            None
        }
    }
}

fn agent_message(
    view: &View,
    numbers: &Numbers,
    downloads: &Downloads,
    uploads: &mut HashMap<String, Vec<u32>>,
    msg: Msg,
) {
    match msg {
        Msg::Pong(pong) => {
            let now = nuvira_proto::now_us();
            let rtt = now.saturating_sub(pong.ping_sent_us);
            numbers.rtt_us.store(rtt, Ordering::Relaxed);
            let offset = pong.agent_us as i64 - ((pong.ping_sent_us + now) / 2) as i64;
            let mut clock = numbers.clock.lock().expect("clock");
            if clock.is_none_or(|(best, _)| rtt <= best) {
                *clock = Some((rtt, offset));
            }
        }
        Msg::Displays(d) => view.emit(ViewEvent::Displays {
            displays: d
                .displays
                .into_iter()
                .map(|d| Display {
                    index: d.index,
                    name: d.name,
                    width: d.width,
                    height: d.height,
                    primary: d.primary,
                })
                .collect(),
            current: d.current,
        }),
        Msg::VideoFormat(f) => view.emit(ViewEvent::Format { width: f.width, height: f.height }),
        Msg::Chat(chat) => view.emit(ViewEvent::Chat { text: chat.text }),
        Msg::Permissions(p) => {
            info!(?p, "permissions of the session");
            view.emit(ViewEvent::Permissions {
                input: p.input,
                clipboard: p.clipboard,
                files: p.files,
                resolution: p.resolution,
                audio: p.audio,
            });
        }
        Msg::Clipboard(clip) => {
            info!(chars = clip.text.chars().count(), "text copied on the computer");
            view.emit(ViewEvent::Clipboard { text: clip.text });
        }
        Msg::RestartUsers(u) => view.emit(ViewEvent::RestartUsers { others: u.others }),
        Msg::RestartState(r) => {
            info!(ok = r.ok, error = r.error, reconnect = r.reconnect, "restart");
            if r.ok && r.reconnect {
                view.restarting.store(true, Ordering::Relaxed);
            }
            view.emit(ViewEvent::Restart { ok: r.ok, error: r.error, reconnect: r.reconnect });
        }
        Msg::ResolutionState(r) => view.emit(ViewEvent::Resolution {
            width: r.width,
            height: r.height,
            adapted: r.adapted,
            error: r.error,
        }),
        Msg::PrivacyState(p) => {
            info!(on = p.on, error = p.error, warning = p.warning, "privacy mode");
            view.emit(ViewEvent::Privacy { on: p.on, error: p.error, warning: p.warning });
        }
        Msg::FsResponse(answer) => {
            // The answer to a download: refused, no stream comes for it; accepted,
            // the stream follows.
            if downloads.contains(answer.id) {
                if !answer.error.is_empty() {
                    downloads.remove(answer.id);
                    view.emit(ViewEvent::TransferDone { id: answer.id, ok: false, message: answer.error });
                }
                return;
            }
            view.emit(ViewEvent::Folder {
                id: answer.id,
                path: answer.path,
                error: answer.error,
                entries: answer
                    .entries
                    .into_iter()
                    .map(|e| Entry { name: e.name, path: e.path, dir: e.dir, size: e.size, modified: e.modified })
                    .collect(),
            });
        }
        Msg::FileReceived(f) => {
            let id = uploads.get_mut(&f.name).and_then(|ids| (!ids.is_empty()).then(|| ids.remove(0)));
            info!(name = f.name, ok = f.ok, message = f.message, "file at the computer");
            if let Some(id) = id {
                view.emit(ViewEvent::TransferDone { id, ok: f.ok, message: f.message });
            }
        }
        _ => {}
    }
}

/// A frame received: its capture-to-arrival and network times, on this clock.
fn measure(numbers: &Numbers, frame: &VideoFrame) {
    let Some((_, offset)) = *numbers.clock.lock().expect("clock") else { return };
    let now = nuvira_proto::now_us() as i64;
    let latency = now - (frame.capture_us as i64 - offset);
    let mut window = numbers.window.lock().expect("window");
    window.0.push((latency.max(0) / 1000) as u32);
    if frame.encoded_us != 0 {
        window.1.push(((now - (frame.encoded_us as i64 - offset)).max(0) / 1000) as u32);
    }
}

/// The feedback for the computer's adaptive bitrate (as the desktop viewer and
/// the web client): median and minimum of the times since the last one.
fn feedback(numbers: &Numbers, elapsed: Duration) -> Option<Feedback> {
    let mut window = numbers.window.lock().expect("window");
    let (latencies, transits) = &mut *window;
    if latencies.is_empty() {
        return None;
    }
    latencies.sort_unstable();
    transits.sort_unstable();
    let p50 = latencies[latencies.len() / 2];
    numbers.latency_ms.store(p50, Ordering::Relaxed);
    let feedback = Feedback {
        latency_ms_p50: p50,
        latency_ms_min: latencies[0],
        frames: latencies.len() as u32,
        window_ms: elapsed.as_millis() as u32,
        transit_ms_p50: transits.get(transits.len() / 2).copied(),
        transit_ms_min: transits.first().copied(),
        ..Default::default()
    };
    latencies.clear();
    transits.clear();
    Some(feedback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_tagged_json() {
        let json = serde_json::to_string(&ViewEvent::Pending { timeout_s: 30 }).unwrap();
        assert_eq!(json, r#"{"type":"pending","timeout_s":30}"#);
        let json = serde_json::to_string(&ViewEvent::Ended { reason: "@x".into() }).unwrap();
        assert_eq!(json, r#"{"type":"ended","reason":"@x"}"#);
    }

    #[test]
    fn the_log_never_shows_what_a_command_holds() {
        let command = |json: &str| format!("{:?}", serde_json::from_str::<Command>(json).unwrap());
        let shown = command(r#"{"cmd":"clipboard","text":"hunter2 è","paste":true}"#);
        assert_eq!(shown, "clipboard, 9 characters, paste true");
        for json in [
            r#"{"cmd":"quality","quality":"hunter2"}"#,
            r#"{"cmd":"list","id":1,"path":"hunter2"}"#,
            r#"{"cmd":"download","id":1,"path":"hunter2","to":"hunter2"}"#,
            r#"{"cmd":"upload","id":1,"path":"hunter2","name":"hunter2"}"#,
        ] {
            assert!(!command(json).contains("hunter2"), "{json}");
        }
    }

    #[test]
    fn close_reasons() {
        use quinn::{ApplicationClose, ConnectionError, VarInt};
        let app = |code: u32, reason: &str| {
            ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: VarInt::from_u32(code),
                reason: reason.as_bytes().to_vec().into(),
            })
        };
        assert_eq!(close_reason(&app(0, "@agent.ended_at_computer")), "@agent.ended_at_computer");
        assert_eq!(close_reason(&app(0, "end of session")), "");
        assert_eq!(close_reason(&app(2, "timed out")), CONNECTION_LOST);
        assert_eq!(close_reason(&ConnectionError::TimedOut), CONNECTION_LOST);
        assert_eq!(close_reason(&ConnectionError::LocallyClosed), "");
    }

    #[test]
    fn reopen_failures() {
        // Worth another attempt: the network, the server, the agent still holding the lost session.
        for reason in [CONNECTION_LOST, PREVIOUS_CLOSING, BUSY, "@server.unreachable", "@net.timeout", "some error"] {
            assert!(reopen_retryable(reason), "{reason}");
        }
        // The agent's refusals end it: ended at the PC, too late for the token, a password no longer right.
        for reason in ["@agent.ended_at_computer", "@agent.reconnect_expired", "@agent.wrong_password", "@agent.rejected"] {
            assert!(!reopen_retryable(reason), "{reason}");
            assert!(!reopen_retryable_answer(reason), "{reason}");
        }
        let json = serde_json::to_string(&ViewEvent::Reconnecting).unwrap();
        assert_eq!(json, r#"{"type":"reconnecting"}"#);
    }

    #[test]
    fn away_is_taken_by_the_view() {
        let (view, mut channels) = View::new(Sink::none());
        assert!(!*view.away.borrow());
        view.command(r#"{"cmd":"away","on":true}"#);
        assert!(*view.away.borrow());
        assert!(!view.away_too_long());
        assert!(view.back.lock().unwrap().is_none());
        view.command(r#"{"cmd":"away","on":false}"#);
        assert!(!*view.away.borrow());
        assert!(view.back.lock().unwrap().is_some());
        // Not a menu command for the agent.
        assert!(channels.commands.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn lost_wait_ends_after_two_minutes_in_front_only() {
        let (view, _channels) = View::new(Sink::none());
        let mut stop = view.stop.subscribe();
        let since = Instant::now() - LOST_WAIT;
        // Away without a limit given: none here (the app keeps its own 5 minutes).
        view.set_away(true, 0);
        assert!(wait_lost(&view, since, CONNECTION_LOST, &mut stop).await.unwrap());
        // Away with a limit: not past it, then past it (ended with the reason).
        view.set_away(true, 300);
        assert!(wait_lost(&view, since, CONNECTION_LOST, &mut stop).await.unwrap());
        *view.away_until.lock().unwrap() = Some(Instant::now() - Duration::from_secs(1));
        let e = wait_lost(&view, since, CONNECTION_LOST, &mut stop).await.unwrap_err();
        assert_eq!(e.downcast_ref::<Denied>().map(|d| d.0.as_str()), Some(BACKGROUND_ENDED));
        // Back in front: 2 minutes again from the return.
        view.set_away(false, 0);
        assert!(wait_lost(&view, since, CONNECTION_LOST, &mut stop).await.unwrap());
        *view.back.lock().unwrap() = Some(Instant::now() - LOST_WAIT);
        assert!(wait_lost(&view, since, CONNECTION_LOST, &mut stop).await.is_err());
    }

    #[test]
    fn feedback_takes_the_median() {
        let numbers = Numbers::default();
        assert!(feedback(&numbers, Duration::from_millis(300)).is_none());
        *numbers.window.lock().unwrap() = (vec![40, 10, 30], vec![5]);
        let f = feedback(&numbers, Duration::from_millis(300)).unwrap();
        assert_eq!((f.latency_ms_p50, f.latency_ms_min, f.frames), (30, 10, 3));
        assert_eq!(f.transit_ms_p50, Some(5));
        assert_eq!(numbers.latency_ms.load(Ordering::Relaxed), 30);
        assert!(numbers.window.lock().unwrap().0.is_empty());
    }
}
