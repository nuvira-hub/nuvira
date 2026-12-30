//! NuviraHub agent — the controlled device.
//!
//! Library used by the `nuvira` app and by the `nuvira-agent` command-line
//! program: it registers with nuvira-server (or waits for direct LAN
//! connections), streams the screen and applies the mouse and keyboard input it
//! receives. With the server it talks to its user through [`AgentEvent`] and [`AgentCommand`].

mod abr;
pub mod access;
#[cfg(target_os = "macos")]
mod behind;
mod camera;
#[cfg(windows)]
mod camera_user;
pub mod cli;
mod connected;
mod credentials;
#[cfg(windows)]
mod credentials_win;
mod diagnostics;
#[cfg(any(windows, test))]
mod display_awake;
#[doc(hidden)]
pub mod elevate;
#[cfg(windows)]
mod elevate_win;
#[cfg(windows)]
pub mod clip_user;
mod encoder_plan;
mod ending;
mod error_reports;
mod files;
mod fsops;
mod gate;
mod guesses;
mod handshake;
mod input;
#[cfg(any(windows, unix))]
pub mod ipc;
mod inventory;
mod lan;
mod netscan;
mod lock;
mod pipeline;
mod policy;
mod printer;
mod pty;
mod recovery;
mod reopen;
mod restart;
mod resume;
pub mod reverse;
mod session_stats;
mod shared;
mod signalling;
#[cfg(windows)]
mod signout;
mod switches;
mod system;
mod terminal;
mod tunnel;
mod video;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nuvira_capture::{Capturer, SyntheticCapturer};
use nuvira_codec::{EncoderPlan, EncoderSettings};
use nuvira_proto::v1::{ControlMessage, control_message::Msg};
use nuvira_transport::signal::TransportMode;
use nuvira_transport::Fingerprint;
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

use connected::{permissions, session};
use ending::{ENDED_AT_COMPUTER, close_reason, normal_end};
use gate::{Gate, authorize_with_code};
use handshake::{control_channel, local_hello, read_auth, read_hello, watched};
use policy::merge_limits;
use signalling::signal_loop;
use video::{recover_screens, video_format};

/// Minimum bitrate of the adaptive control.
const MIN_BITRATE: u32 = 500_000;
/// Parity of the video as datagrams (shards per data shard): at the start, and the
/// range it moves in with the losses reported (3 × the share lost, plus the minimum).
const FEC_START: f64 = 0.2;
const FEC_MIN: f64 = 0.1;
const FEC_MAX: f64 = 0.5;

/// Rejection reasons sent to the viewer are translation keys (`@key`, see
/// nuvira-i18n): the viewer shows them in its own language.
const WRONG_PASSWORD: &str = "@agent.wrong_password";
/// The permanent password is right, the two-factor code is missing.
const CODE_REQUIRED: &str = "@agent.code_required";
/// The viewer's computer is not among those allowed to connect.
const NOT_ALLOWED: &str = "@agent.not_allowed";
/// Two-factor codes: after this many wrong ones in [`CODE_WINDOW`], the permanent
/// passwords are refused until the window has passed.
const CODE_MAX_WRONG: usize = 5;
const CODE_WINDOW: Duration = Duration::from_secs(600);

/// Time given to the person at the PC to accept a connection request.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);
/// With the rule "record every session", how long the viewer has to start recording.
const RECORDING_START: Duration = Duration::from_secs(15);
/// How long the agent waits for each message of the handshake before the viewer
/// has authenticated: its Hello, then its password (a viewer sends each at once,
/// one round trip after the previous one). The confirmation by the person at the
/// PC ([`CONFIRM_TIMEOUT`]) and the two-factor code have their own, longer waits.
pub const HANDSHAKE_READ: Duration = Duration::from_secs(10);
/// Sessions through the server whose viewer has not authenticated yet: they do
/// not make the computer busy (anyone who knows the ID can start one), but at
/// most this many wait for their password at once; more are refused as busy.
pub const MAX_PENDING_SESSIONS: u32 = 8;
/// Largest message accepted on the control stream before the viewer has
/// authenticated (a Hello is about 100 bytes) and on the input stream (events are
/// a few bytes, a typed text a few characters); after authentication the control
/// stream takes [`nuvira_proto::framing::MAX_MESSAGE_LEN`] (clipboard texts).
pub const HANDSHAKE_MESSAGE_LIMIT: usize = 64 * 1024;

/// How to capture and encode the screen.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Screen to stream; `None` = the primary one.
    pub display: Option<usize>,
    /// Synthetic image (width, height, fps) instead of the screen (tests).
    pub synthetic: Option<(u32, u32, u32)>,
    /// Maximum bitrate in kbit/s.
    pub bitrate_kbps: u32,
    pub fps: u32,
    /// Encoder chosen at start-up (see `nuvira_codec::plan_encoder`).
    pub plan: EncoderPlan,
    /// Fixed bitrate instead of adapting it to the network.
    pub fixed_bitrate: bool,
    /// Ignores the viewer's mouse and keyboard.
    pub view_only: bool,
}

impl AgentConfig {
    pub fn encoder_settings(&self) -> EncoderSettings {
        EncoderSettings { bitrate_bps: self.bitrate_kbps * 1000, max_fps: self.fps, ..Default::default() }
    }

    fn open_capturer(&self) -> Result<Box<dyn Capturer>> {
        match self.synthetic {
            Some((w, h, fps)) => Ok(Box::new(SyntheticCapturer::new(w, h, fps))),
            None => {
                // DMA-BUF capture where the encoder takes it (VA-API with video processing).
                #[cfg(target_os = "linux")]
                nuvira_capture::set_dmabuf_modifiers(if self.plan == EncoderPlan::Software {
                    Vec::new()
                } else {
                    nuvira_codec::dmabuf_import_modifiers()
                });
                let capturer = nuvira_capture::open(self.display)?;
                // Windows: the display stays on while the session captures it (VID-10).
                #[cfg(windows)]
                let capturer = display_awake::wrap(capturer);
                Ok(capturer)
            }
        }
    }
}

/// Synthetic image in the "WxH@FPS" format, e.g. "1920x1080@60".
pub fn parse_synthetic(spec: &str) -> Result<(u32, u32, u32)> {
    let (size, fps) = spec.split_once('@').unwrap_or((spec, "60"));
    let (w, h) = size.split_once('x').context("expected format WxH@FPS, e.g. 1920x1080@60")?;
    Ok((w.parse()?, h.parse()?, fps.parse()?))
}

/// How to reach nuvira-server and how to handle requests.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// host[:port] of the server.
    pub server_name: String,
    /// Expected certificate fingerprint; without it, the remembered one is used (or remembered).
    pub server_key: Option<Fingerprint>,
    pub transport: TransportMode,
    /// URL of the WebSocket fallback; without it, `ws://<server>:<port>/nuvira`.
    pub server_ws: Option<String>,
    pub identity_path: PathBuf,
    /// Whoever uses the temporary password must be confirmed by the person at the PC
    /// (event [`AgentEvent::Incoming`]). Without it, the password is enough.
    pub confirm: bool,
    /// Permanent password for unattended access: never confirmed.
    pub permanent_password_hash: Option<String>,
    /// Automated tests: where to write "ID password" once registered.
    pub info_file: Option<PathBuf>,
    /// Started for unattended access (by the service): it comes back by itself after
    /// a restart of the computer, which the viewer may then ask for.
    pub unattended: bool,
    /// An app at this computer shows the agent's events and answers its questions
    /// (the app's own agent, or `--ipc`): without it the remote camera, which asks
    /// the person every time, is not offered.
    pub app: bool,
}

/// What happens, for whoever shows the state to the user (also through the local
/// channel between service and app, see [`ipc`]).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    Connecting,
    /// Registered on the server: reachable with this ID.
    Online {
        device_id: String,
        websocket: bool,
    },
    Offline {
        /// Empty when the network dropped a connection that worked.
        reason: String,
    },
    /// Current temporary password (at start-up and after [`AgentCommand::NewPassword`]).
    Password {
        password: String,
    },
    /// Someone typed the temporary password: answer with
    /// [`AgentCommand::Respond`] within [`CONFIRM_TIMEOUT`].
    Incoming {
        session_id: String,
        viewer_id: String,
        viewer_name: String,
        /// A technician who took this device's support request (support queue).
        #[serde(default)]
        support: bool,
        /// A direct connection on the local network without the server, from a
        /// viewer whose name and ID nobody vouched for (`crate::lan`).
        #[serde(default)]
        local: bool,
        /// The request is for a session without the screen with the system tools
        /// (terminal, files, processes, services, logs).
        #[serde(default)]
        no_screen: bool,
    },
    /// The request is no longer pending (expired or already answered).
    IncomingClosed {
        session_id: String,
    },
    SessionStarted {
        viewer_id: String,
        viewer_name: String,
        direct: bool,
        /// Terminal only, no desktop: nothing shows on the screen.
        #[serde(default)]
        terminal: bool,
        /// A session without the screen with the system tools (with `terminal`).
        #[serde(default)]
        no_screen: bool,
        /// The technician reconnected by itself after a network loss: the same
        /// session as the one that ended a moment before (not asked again).
        #[serde(default)]
        reconnected: bool,
    },
    SessionEnded {
        error: Option<String>,
    },
    /// Who joined the session in progress besides the viewer who started it
    /// (shared sessions): at every change, empty when the last one leaves.
    Guests {
        names: Vec<String>,
    },
    /// Chat message from the controlling side.
    Chat {
        text: String,
    },
    /// File sent by the controlling side, saved in `path`.
    FileReceived {
        name: String,
        path: String,
    },
    /// The controlling side started (`on`) or stopped recording the session.
    Recording {
        on: bool,
    },
    /// What the session in progress has (`offered`) and what the person at the PC
    /// switched off of it (`off`), by name: "input", "clipboard", "files",
    /// "terminal", "tunnel", "print", "resolution", "audio", "system", "camera",
    /// "credentials". At the
    /// start and at every change.
    Permissions {
        offered: Vec<String>,
        off: Vec<String>,
    },
    /// This device's alias on the server, and why the one asked for is not it.
    Alias {
        alias: String,
        error: String,
    },
    /// The technician's microphone is played here (`on`), or not any more.
    Microphone {
        on: bool,
    },
    /// The rules of unattended access of this computer, as the app shows them (no
    /// hashes, no secret): at the start and when the app asks ([`AgentCommand::GetAccess`]).
    Access {
        view: access::View,
    },
    /// Rules of the server that the app shows (at the registration and when they change).
    Rules {
        recording_required: bool,
        /// The computer is locked at the end of every session.
        #[serde(default)]
        lock_required: bool,
        /// Sessions end after this many minutes without activity (0: no rule).
        #[serde(default)]
        idle_minutes: u32,
        /// The computer is never announced on the local network.
        #[serde(default)]
        lan_off: bool,
        /// The app shows no tray icon (except during a session).
        #[serde(default)]
        no_tray: bool,
        /// The server's rules about error reports (the app shows its switches
        /// locked when they are not left to the person).
        #[serde(default)]
        error_rules: nuvira_reports::Rules,
    },
    /// The server kept an error report the app handed over
    /// ([`AgentCommand::SendErrorReports`]).
    ErrorReportStored {
        id: String,
    },
    /// The error reports' choice kept in the agent's data folder (for the
    /// service's agent: the installer's or the last app's), at the start and
    /// when it changes: an app with no choice of its own starts from it (the
    /// service's folder is not readable by the person).
    ErrorReportsChoice {
        send: bool,
        project: bool,
        /// The installation's choice, not changed in the app since: the app takes
        /// it also over a choice of its own.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        installer: bool,
        /// The random installation ID of that choice (empty while off): the app
        /// takes it, so that the computer is one installation at the developers.
        /// Never the device's ID.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        installation: String,
    },
    /// State of this device's support request (support queue, NuviraHub Pro):
    /// its place in the queue, who took it, or closed.
    Support {
        position: u32,
        taken_by: String,
        closed: bool,
        /// Why the request was not queued ("@key"), e.g. an expired invitation.
        #[serde(default)]
        error: String,
        /// The technician the request is for (an invitation).
        #[serde(default)]
        invited_by: String,
    },
    /// The technician changed something with the system tools (it worked), for
    /// the strip: `what` is "process_ended", "service_started", "service_stopped",
    /// "service_restarted" or "service_start_changed"; `name` the process's name
    /// or the service's display name.
    SystemAction {
        what: String,
        name: String,
    },
    /// The technician wants to see this computer's camera (remote camera): ask
    /// the person, every time, and answer with [`AgentCommand::RespondCamera`]
    /// within [`CONFIRM_TIMEOUT`].
    CameraRequest {
        request_id: String,
        session_id: String,
        viewer_id: String,
        viewer_name: String,
    },
    /// The question is no longer pending (answered, expired, the technician gave up).
    CameraRequestClosed {
        request_id: String,
    },
    /// The technician sees the camera (`on`), or not any more.
    Camera {
        on: bool,
        #[serde(default)]
        viewer_name: String,
    },
    /// The technician asks to continue as administrator ([`elevate`]): ask the
    /// person and answer with [`AgentCommand::RespondElevate`] within
    /// [`CONFIRM_TIMEOUT`]. The remote keyboard and mouse are off meanwhile.
    ElevateRequest {
        request_id: String,
        viewer_id: String,
        viewer_name: String,
    },
    /// The question is no longer pending (answered, expired, the technician gave up).
    ElevateRequestClosed {
        request_id: String,
    },
    /// The session goes on as administrator (`on`), or could not (`error`, "@key":
    /// it goes on as it was).
    Elevated {
        on: bool,
        #[serde(default)]
        error: String,
    },
    /// A saved credential (S6) was typed here for the technician (`ok`), or the
    /// attempt stopped (checked and refused at the field, the desktop changed):
    /// for the strip, never with the user name nor the password. `account` is the
    /// technician's account on the server, `name` the credential's.
    CredentialTyped {
        viewer_name: String,
        account: String,
        name: String,
        ok: bool,
    },
}

/// What the person at the PC asks for.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum AgentCommand {
    Respond {
        session_id: String,
        accept: bool,
    },
    /// The answer of the person at the PC to [`AgentEvent::CameraRequest`].
    /// `no_app` is set by the agent's side of the local channel when no app is
    /// there to ask (never by the app).
    RespondCamera {
        request_id: String,
        accept: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_app: bool,
    },
    /// The answer of the person at the PC to [`AgentEvent::ElevateRequest`].
    RespondElevate {
        request_id: String,
        accept: bool,
    },
    EndSession,
    /// Generates a new temporary password (answer: [`AgentEvent::Password`]).
    NewPassword,
    /// Chat message for the controlling side (session in progress).
    Chat {
        text: String,
    },
    /// Asks the server's team for support (support queue, NuviraHub Pro).
    RequestSupport {
        message: String,
        /// An invitation's code: the request is for the technician who made it.
        #[serde(default)]
        invite: String,
        /// The person asking, as typed in the app ("" not given). Defaulted, so
        /// the commands of an app older than the agent (service) still parse.
        #[serde(default)]
        user_name: String,
        #[serde(default)]
        user_email: String,
    },
    CancelSupport,
    /// The person at the PC allows privacy mode or not (app settings). Kept in the
    /// agent's data folder, so that it holds also while the app is closed.
    AllowPrivacy {
        allow: bool,
    },
    /// The person at the PC allows the remote terminal or not (kept like `AllowPrivacy`).
    AllowTerminal {
        allow: bool,
    },
    /// The person at the PC allows TCP tunnels to the local network or not.
    AllowTunnel {
        allow: bool,
    },
    /// The person at the PC allows the system tools (processes, services, logs)
    /// or not (kept like `AllowPrivacy`; allowed until the app says otherwise).
    AllowSystemTools {
        allow: bool,
    },
    /// The person at the PC lets technicians ask to see the camera, or not (kept
    /// like `AllowPrivacy`; allowed until the app says otherwise: the person is
    /// asked at every view anyway).
    AllowCamera {
        allow: bool,
    },
    /// The person at the PC allows remote printing or not (the NuviraHub printer
    /// sends what is printed on it to the technician).
    AllowPrint {
        allow: bool,
    },
    /// The person at the PC allows whoever controls it to record the session or not
    /// (the app shows a notice while it happens).
    AllowRecording {
        allow: bool,
    },
    /// The person at the PC lets this computer be announced on the local network
    /// or not ("On this network" in the apps there; kept like `AllowPrivacy`).
    LanVisible {
        visible: bool,
    },
    /// The app wants the rules of unattended access again (it saved new ones).
    GetAccess,
    /// A readable name instead of the ID on the server ("" none).
    SetAlias {
        alias: String,
    },
    /// The person at the PC mutes the technician's microphone, or not.
    MuteMicrophone {
        muted: bool,
    },
    /// Sessions end after this many minutes without activity from the viewer, 0
    /// never (kept like `AllowPrivacy`).
    IdleMinutes {
        minutes: u32,
    },
    /// The person at the PC wants the computer locked when a session ends, or not
    /// (kept like `AllowPrivacy`).
    LockOnEnd {
        on: bool,
    },
    /// Switches something off (or back on) for the session in progress only, from the
    /// strip of the app: `name` as in [`AgentEvent::Permissions`].
    Switch {
        name: String,
        on: bool,
    },
    /// The person's choice about error reports, kept in the agent's data folder
    /// (for the service's agent: the copy its own crash files follow).
    ErrorReportsChoice {
        send: bool,
        #[serde(default)]
        project: bool,
        /// The app's choice as it had it, sent at each connection (not a change
        /// made now): it does not replace an installation's newer choice.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stored: bool,
        /// With a change made now: the app's installation ID for it, which this
        /// agent keeps too (one ID per computer from the first report on).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        installation: String,
    },
    /// The app's crash reports, filtered, for the device's server (answer:
    /// [`AgentEvent::ErrorReportStored`] for each one the server kept).
    SendErrorReports {
        reports: Vec<ErrorReportItem>,
    },
}

/// A crash report of the app for the device's server (as `ErrorReport` of the
/// signalling protocol), already filtered by the app.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ErrorReportItem {
    pub id: String,
    pub component: String,
    pub version: String,
    pub os: String,
    pub time: i64,
    pub message: String,
    pub location: String,
    pub text: String,
}

/// Choices of the person at the PC kept by the agent (`permissions.json` in its
/// data folder): with the service it is the service's protected folder.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct Permissions {
    #[serde(default = "yes")]
    privacy: bool,
    #[serde(default = "yes")]
    terminal: bool,
    #[serde(default = "yes")]
    tunnel: bool,
    #[serde(default = "yes")]
    print: bool,
    #[serde(default = "yes")]
    recording: bool,
    /// The system tools (processes, services, logs).
    #[serde(default = "yes")]
    system_tools: bool,
    /// Technicians may ask to see the camera (remote camera).
    #[serde(default = "yes")]
    camera: bool,
    /// Lock the computer when a session ends.
    #[serde(default)]
    lock_on_end: bool,
    /// Sessions end after this many minutes without activity (0: never).
    #[serde(default)]
    idle_minutes: u32,
    /// Announced on the local network ("On this network" in the apps there).
    #[serde(default = "yes")]
    lan: bool,
}

fn yes() -> bool {
    true
}

impl Permissions {
    fn path() -> PathBuf {
        nuvira_transport::identity::data_dir().join("permissions.json")
    }

    fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Self {
                privacy: true,
                terminal: true,
                tunnel: true,
                print: true,
                recording: true,
                system_tools: true,
                camera: true,
                lock_on_end: false,
                idle_minutes: 0,
                lan: true,
            })
    }

    fn save(self) {
        let path = Self::path();
        let result = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, serde_json::to_string(&self).unwrap_or_default()));
        if let Err(e) = result {
            warn!("{} not saved: {e}", path.display());
        }
    }
}

/// Random 8-character password that is easy to dictate (no 0/O, 1/l/I).
pub use nuvira_secret::random_password;

/// Linux (glibc): the allocator's thresholds for a process running the agent.
pub use pipeline::fixed_allocator_thresholds;

/// Constant-time comparison (does not reveal how many leading characters are right).
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// LAN mode without a server (phase 0): waits for direct connections on the given UDP port.
pub async fn serve_direct(
    config: AgentConfig,
    port: u16,
    once: bool,
    fingerprint_file: Option<PathBuf>,
) -> Result<()> {
    nuvira_input::privacy::recover();
    recover_screens(&nuvira_transport::identity::data_dir());
    let bind: SocketAddr = ([0, 0, 0, 0], port).into();
    let (endpoint, fingerprint) = nuvira_transport::server_endpoint(bind)?;
    info!("waiting for the viewer on UDP {bind}");
    let fingerprint = nuvira_transport::fingerprint_hex(&fingerprint);
    info!("agent fingerprint: {fingerprint}");
    if let Some(path) = &fingerprint_file {
        std::fs::write(path, &fingerprint).with_context(|| format!("writing {}", path.display()))?;
    }

    // One session at a time: later connections wait in the queue.
    while let Some(incoming) = endpoint.accept().await {
        let conn = match incoming.await {
            Ok(conn) => conn,
            Err(e) => {
                warn!("connection failed: {e}");
                continue;
            }
        };
        let peer = nuvira_transport::p2p::canonical(conn.remote_address());
        info!("viewer connected from {peer}");
        let result = match control_channel(&conn).await {
            Ok(streams) => session(conn.clone(), streams, &config, None, None).await,
            Err(e) => Err(e),
        };
        let result = normal_end(result);
        match &result {
            Ok(()) => info!("session with {peer} ended"),
            Err(e) => warn!("session with {peer} ended: {e:#}"),
        }
        conn.close(0u32.into(), &close_reason(&result));
        if once {
            break;
        }
    }
    endpoint.wait_idle().await;
    Ok(())
}

/// How long the agent that is leaving waits for its sessions to close (its
/// service kills it 5 s after asking).
const LEAVE_WAIT: Duration = Duration::from_secs(2);

/// The agent is asked to end by its service (SIGTERM, see `cli`), with the close
/// reason of its sessions ([`ending::SIGNIN_LEFT`] at the sign-in screen,
/// [`ending::AGENT_RESTARTING`] in a person's session): [`serve_via_server`]
/// closes the sessions with it ([`leave`]) and returns. Not through the
/// signalling loop: the sessions go on without it (another agent registering with
/// the same ID can cut it first).
pub(crate) struct LeaveSignal {
    asked: Notify,
    key: std::sync::OnceLock<&'static str>,
    /// The sessions are closed: the process can exit at once (the runtime's
    /// shutdown would wait for blocking threads, delaying the next agent).
    done: Notify,
}

impl LeaveSignal {
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn ask(&self, key: &'static str) {
        let _ = self.key.set(key);
        self.asked.notify_one();
    }

    async fn asked(&self) -> &'static str {
        self.asked.notified().await;
        self.key.get().copied().unwrap_or(ending::AGENT_RESTARTING)
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) async fn done(&self) {
        self.done.notified().await;
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn was_asked(&self) -> bool {
        self.key.get().is_some()
    }
}

pub(crate) static LEAVE: LeaveSignal =
    LeaveSignal { asked: Notify::const_new(), key: std::sync::OnceLock::new(), done: Notify::const_new() };

/// The agent was started for the sign-in screen (`--signin-screen`: Linux greeter,
/// macOS LoginWindow), or the Windows service's agent found nobody signed in to
/// its session (`cli`). Nobody is signed in there, and the agent runs as root (an
/// X11 greeter, macOS), as the greeter's own account (GDM) or as SYSTEM (Windows):
/// it serves the screen to sign in, nothing beyond it. Files (sending, receiving,
/// the file manager, the files of the clipboard), the terminal and switch sides are
/// refused (`@agent.no_user`) and not offered in the `Hello`; on Linux and macOS
/// tunnels and the system tools too (on Windows they are the same as with someone
/// signed in: the system tools run as SYSTEM anyway).
static SIGNIN_SCREEN: AtomicBool = AtomicBool::new(false);

/// See [`SIGNIN_SCREEN`]; set once, before the agent serves anything.
pub(crate) fn set_signin_screen() {
    SIGNIN_SCREEN.store(true, Ordering::Relaxed);
}

/// See [`SIGNIN_SCREEN`].
pub(crate) fn at_signin_screen() -> bool {
    SIGNIN_SCREEN.load(Ordering::Relaxed)
}

/// Windows: the service started the agent that takes this one's place (a user
/// switch, someone signing in to the sign-in screen's session): once it took the
/// ID on the server this agent does not register again, it only serves its
/// sessions until the service asks it to leave (`signout`).
pub(crate) static SUCCEEDED: AtomicBool = AtomicBool::new(false);

/// Windows: the computer restarts or shuts down (`signout`): the agent leaves as
/// at a sign-out, but hands no session over to the agent after the restart (a
/// restart starts afresh: the viewer connects again with its password). Never set
/// on other systems.
pub(crate) static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// The exit code of an agent that left ([`LEAVE`]): 0 after its service's SIGTERM,
/// the restart code when the leave came from [`leave_and_restart`].
pub(crate) static LEAVE_EXIT: AtomicI32 = AtomicI32::new(0);

/// macOS: the person's agent got the "quit" Apple event (`mac_links` in the app:
/// the person signing out, macOS's "Quit & Reopen" after a permission): it leaves as
/// on its service's SIGTERM, closing its sessions with their reason first
/// ([`ending::AGENT_RESTARTING`]: the viewers wait for the agent that takes the ID
/// next, the sign-in screen's after a sign-out), then ends with `exit_code`, which
/// launchd starts again. Without the SIGTERM handler (an agent not run by a
/// service) the signal ends the process at once, as before.
#[cfg(unix)]
pub fn leave_and_restart(exit_code: i32) {
    LEAVE_EXIT.store(exit_code, Ordering::Relaxed);
    // SAFETY: raise has no preconditions.
    unsafe { libc::raise(libc::SIGTERM) };
}

/// Why `end_session` woke a session: the agent leaving, or the person at the PC.
fn ended_by_notice(ctx: &SessionContext) -> ending::EndedBy {
    match *ctx.leaving.lock().expect("leaving") {
        Some(key) => {
            info!(key, "session ended: the agent ends");
            ending::EndedBy::Leaving(key)
        }
        None => {
            info!("session ended by the person at the PC");
            ending::EndedBy::AtComputer
        }
    }
}

/// Waits until the session is to be ended from outside ([`leave`], the person at
/// the PC), or returns at once when the agent is leaving already. `leave` wakes
/// only the sessions waiting at that moment: one still connecting then (the route
/// accepted, the viewer not connected yet, seen at a sign-in when the desktop's
/// autostart restarts the agent) reached its wait later and ran on until the agent
/// exited, without the close and its reason, so the viewer froze until its
/// timeout instead of connecting again to the next agent.
pub(crate) async fn end_requested(ctx: &SessionContext) {
    let mut notified = std::pin::pin!(ctx.end_session.notified());
    // Registered before the check: a `leave` right after it still wakes this one.
    notified.as_mut().enable();
    if ctx.leaving.lock().expect("leaving").is_some() {
        return;
    }
    notified.await;
}

/// The agent ends ([`LEAVE`]): every session, connecting or in progress, is
/// closed with `key` (viewers that know it connect again to the agent that takes
/// the ID next), and given a moment to close.
async fn leave(ctx: &SessionContext, key: &'static str) {
    info!(sessions = ctx.attempts.load(Ordering::Relaxed), "the agent ends: its sessions are closed first");
    // Windows: a restart or a shut-down from inside the computer (`signout`). The
    // viewers are told as after a restart they asked for (`RestartState`, which
    // every viewer with the restart understands): they wait up to 10 minutes for
    // the computer instead of the 2 of an agent's restart, which a slow restart
    // outlasted (W11 VM, back after 2:06, 2026-12-18). The answer goes first,
    // then the close; and no new session meanwhile.
    #[cfg(windows)]
    if SHUTTING_DOWN.load(Ordering::Relaxed) {
        *ctx.restarting.lock().expect("restarting") = Some(Instant::now());
        ctx.computer_restarting.send_replace(true);
        if ctx.busy.load(Ordering::Relaxed) > 0 {
            tokio::time::sleep(RESTART_NOTICE_WAIT).await;
        }
    }
    *ctx.leaving.lock().expect("leaving") = Some(key);
    // The announcement on the local network is withdrawn meanwhile (Windows keeps
    // one not withdrawn until the computer restarts: the next agent's got another
    // name, and a fresh viewer dialed a dead port), waited for at the end.
    let withdrawn = lan::withdraw(ctx, LAN_WITHDRAW_WAIT);
    let withdrawn = async {
        if let Some(w) = withdrawn {
            w.await
        }
    };
    let mut withdrawn = std::pin::pin!(withdrawn);
    let mut withdrawn_done = false;
    // The listeners on the local network are let go as soon as their sessions are
    // gone (at once without any): the next agent can take the usual port sooner.
    let mut released = std::pin::pin!(lan::released(ctx));
    let mut released_done = false;
    // Windows: the record for the next agent is written before the sessions are
    // closed. The sign-in screen's session is closed by Windows less than a
    // second after the person's session takes the console (a user switch and
    // back), often before the end of the session is processed.
    #[cfg(windows)]
    if ctx.unattended && !SHUTTING_DOWN.load(Ordering::Relaxed) {
        // Also a session lost a moment ago on the network, still waiting for its viewer.
        ctx.resume.lost_now(Instant::now());
        if ctx.resume.hand_over(&ctx.access_dir, Instant::now(), std::time::SystemTime::now()) {
            info!("the session can be reopened by its viewer on the agent that comes next");
        }
    }
    ctx.end_session.notify_waiters();
    let deadline = Instant::now() + LEAVE_WAIT;
    while ctx.attempts.load(Ordering::Relaxed) > 0 && Instant::now() < deadline {
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
            () = &mut withdrawn, if !withdrawn_done => withdrawn_done = true,
            () = &mut released, if !released_done => released_done = true,
        }
    }
    // The closes of the direct connections on the local network go out before the
    // process exits (a session through the server waits for its own endpoint):
    // without it the viewer got a QUIC stateless reset ("reset by peer") instead
    // of the close with its reason, and closed its window instead of waiting for
    // the next agent (LAB, 2026-12-18).
    if !released_done && tokio::time::timeout(LAN_CLOSE_WAIT, &mut released).await.is_err() {
        info!("the closes on the local network were not all confirmed in time");
    }
    if !withdrawn_done {
        withdrawn.await;
    }
}

/// How long an agent that leaves waits for the system to confirm the withdrawal
/// of its announcement on the local network (it goes on meanwhile).
const LAN_WITHDRAW_WAIT: Duration = Duration::from_millis(600);

/// How long the viewers are given to get the notice of a restart from inside the
/// computer before their sessions are closed ([`leave`]); the same pause as after
/// a restart asked by the viewer (`connected`).
#[cfg(windows)]
const RESTART_NOTICE_WAIT: Duration = Duration::from_millis(300);

/// A session closed because the agent leaves: how long its close is given to go
/// out before the session is taken down (`signalling`, `lan`). Taking it down can
/// hold the runtime's thread (the capture of a desktop going away), and the close
/// waited behind it while Windows ended the sign-in screen's agent less than a
/// second after a switch back: its viewer froze until its 10 s timeout.
const CLOSE_FLUSH: Duration = Duration::from_millis(150);

/// How long an agent that leaves waits for the closes of its direct connections
/// on the local network to go out (within the 3 s it has, see `cli`).
const LAN_CLOSE_WAIT: Duration = Duration::from_millis(800);

/// Registers the device with nuvira-server and accepts the incoming sessions.
/// If the server goes away, it reconnects. It ends only when `commands` is closed.
///
/// The app's own agent on Windows may hand a session over to an agent that runs
/// as administrator ([`elevate`]): meanwhile this passes events and commands on,
/// then the agent here takes its place again.
pub async fn serve_via_server(
    config: AgentConfig,
    opts: ServerOptions,
    password: Arc<Mutex<String>>,
    events: mpsc::UnboundedSender<AgentEvent>,
    commands: mpsc::UnboundedReceiver<AgentCommand>,
) -> Result<()> {
    elevate::serve(config, opts, password, events, commands, elevate::system_starter()).await
}

/// How [`serve_once`] ended.
pub(crate) enum Served {
    /// The commands were closed, or the agent left ([`LEAVE`]).
    Over,
    /// The session was handed over to the agent that runs as administrator.
    HandedOver(elevate::Link),
    /// macOS: another session is in front of the Mac ([`behind`]).
    #[cfg(target_os = "macos")]
    Behind,
}

/// What an agent keeps from the one before it, or is given by [`elevate`].
#[derive(Default)]
pub(crate) struct Kept {
    /// The device key, when it is not read from [`ServerOptions::identity_path`].
    pub(crate) identity: Option<Arc<nuvira_transport::identity::Identity>>,
    /// The person's settings, when they are not read from the data folder.
    pub(crate) permissions: Option<Permissions>,
    pub(crate) resume: Arc<resume::Resumes>,
    pub(crate) reports: Arc<Reports>,
    /// Commands the person gave meanwhile, applied first.
    pub(crate) commands: Vec<AgentCommand>,
    /// This is the agent that runs as administrator: it serves the session handed
    /// over to it and nothing else.
    pub(crate) only_resumed: bool,
    /// How to start one.
    pub(crate) starter: Option<elevate::Starter>,
}

/// One agent registered on the server, until it is over or replaced.
pub(crate) async fn serve_once(
    config: AgentConfig,
    opts: ServerOptions,
    password: Arc<Mutex<String>>,
    events: mpsc::UnboundedSender<AgentEvent>,
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    kept: Kept,
) -> Result<Served> {
    let t0 = Instant::now();
    // A privacy mode left on by a killed agent (Linux: local devices still off).
    nuvira_input::privacy::recover();
    // Screens left at a session's resolution by a killed agent.
    recover_screens(opts.identity_path.parent().unwrap_or(&nuvira_transport::identity::data_dir()));
    let recovered = t0.elapsed();
    let server = nuvira_transport::resolve_addr(&opts.server_name, nuvira_transport::signal::DEFAULT_PORT)?;
    let resolved = t0.elapsed();
    // On a blocking thread: it waits while the system keeps the key locked (a
    // keyring not opened yet at boot), which must not hold a runtime worker
    // (review NET-14).
    let identity = match kept.identity {
        Some(identity) => identity,
        None => {
            let identity_path = opts.identity_path.clone();
            let read = tokio::task::spawn_blocking(move || {
                nuvira_transport::identity::Identity::load_or_create(&identity_path)
            });
            Arc::new(read.await??)
        }
    };
    // A slow start said with its steps (OBS-1, see `cli::run`).
    if t0.elapsed() >= Duration::from_secs(1) {
        info!(?recovered, ?resolved, total = ?t0.elapsed(), "slow start: screens recovered, server resolved, device key read");
    }
    let permissions = kept.permissions.unwrap_or_else(Permissions::load);
    let access_dir = opts
        .identity_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(nuvira_transport::identity::data_dir);
    let elevation = kept.starter.map(|starter| {
        Arc::new(elevate::Elevation::new(starter, &config, &opts, identity.clone(), password.clone()))
    });
    let ctx = Arc::new(SessionContext {
        config,
        password,
        permanent: opts.permanent_password_hash.clone(),
        confirm: opts.confirm,
        pending: Mutex::new(HashMap::new()),
        events,
        chat: Mutex::new(None),
        busy: AtomicU32::new(0),
        attempts: AtomicU32::new(0),
        claims: Mutex::new(None),
        waiting: Mutex::new(None),
        end_session: Notify::new(),
        leaving: Mutex::new(None),
        ends: Default::default(),
        hosts: Default::default(),
        shared: Mutex::new(None),
        handover: Mutex::new(None),
        // Windows: the session of the service's agent that left a moment ago (a
        // sign-out, a sign-in at the sign-in screen), for its viewer (`resume`).
        resume: match cfg!(windows) && opts.unattended {
            true => Arc::new(resume::Resumes::taken_over(
                &access_dir,
                Instant::now(),
                std::time::SystemTime::now(),
            )),
            false => kept.resume,
        },
        policy: Default::default(),
        console_access: Mutex::new(None),
        support_ticket: Mutex::new(None),
        support_request: Mutex::new(None),
        allow_privacy: AtomicBool::new(permissions.privacy),
        allow_terminal: AtomicBool::new(permissions.terminal),
        allow_tunnel: AtomicBool::new(permissions.tunnel),
        allow_print: AtomicBool::new(permissions.print),
        allow_recording: AtomicBool::new(permissions.recording),
        allow_system_tools: AtomicBool::new(permissions.system_tools),
        allow_camera: AtomicBool::new(permissions.camera),
        camera_pending: Default::default(),
        credentials: Default::default(),
        app: opts.app,
        allow_lan: AtomicBool::new(permissions.lan),
        lock_on_end: AtomicBool::new(permissions.lock_on_end),
        lock_asked: AtomicBool::new(false),
        idle_minutes: AtomicU32::new(permissions.idle_minutes),
        mic_muted: tokio::sync::watch::channel(false).0,
        access_dir,
        last_code_step: AtomicU64::new(0),
        wrong_codes: Mutex::new(Vec::new()),
        guesses: Mutex::new(Default::default()),
        reports: kept.reports,
        only_resumed: kept.only_resumed,
        elevation,
        usage: Default::default(),
        features: Mutex::new(Vec::new()),
        unattended: opts.unattended,
        restarting: Mutex::new(None),
        computer_restarting: tokio::sync::watch::channel(false).0,
        switches: Mutex::new(None),
        lan_id: Mutex::new(None),
        lan_wake: Notify::new(),
        lan_listeners: Mutex::new(Vec::new()),
        lan_announcer: Mutex::new(None),
    });
    // The ID and the rules last known for this server, then the computer on the
    // local network, also while the server cannot be reached.
    let known = opts.server_key.or_else(|| nuvira_transport::signal::known_server::get(&opts.server_name));
    lan::restore(&ctx, known.as_ref().map(|f| f.as_slice()));
    // Goes with this future: the app runs its agent in a task it aborts when it
    // hands over to the service's agent (unattended access installed) or starts
    // again with another server. Spawned alone, the local network's part outlived
    // it: its listener answered direct connections with the old agent's passwords
    // and its announcement made the service agent's collide (live test of A1 on
    // Linux, 2026-12-21).
    let _lan = LanGuard { ctx: ctx.clone(), task: tokio::spawn(lan::run(ctx.clone(), identity.clone())) };
    // The service's agent sends its folder's crash reports to the developers (the
    // app does it for its own folder).
    if opts.unattended {
        error_reports::spawn_project_sender(ctx.clone());
    }
    let current = ctx.password.lock().expect("password").clone();
    let _ = ctx.events.send(AgentEvent::Password { password: current });
    let _ = ctx.events.send(AgentEvent::Access { view: access::View::of(&ctx.access_dir) });
    if let Some(c) = nuvira_reports::Choice::load(&error_reports::folder(&ctx)) {
        let _ = ctx.events.send(AgentEvent::ErrorReportsChoice {
            send: c.send,
            project: c.project,
            installer: c.installer,
            installation: c.installation,
        });
    }

    // The person's commands: those the agent answers itself go at once, also while
    // the server cannot be reached (a request on the local network accepted, a
    // session ended); the rest wait for the server in `signal_loop`. A request let
    // in only by the person's answer was never accepted with the server down (live
    // test on macOS, 2026-12-23).
    let (server_tx, mut server_commands) = mpsc::unbounded_channel::<AgentCommand>();
    for command in kept.commands {
        if let Some(command) = signalling::local_command(&ctx, command) {
            let _ = server_tx.send(command);
        }
    }
    let pump = {
        let ctx = ctx.clone();
        async move {
            while let Some(command) = commands.recv().await {
                if let Some(command) = signalling::local_command(&ctx, command) {
                    let _ = server_tx.send(command);
                }
            }
        }
    };
    let serve = async {
        let mut back_to_udp = false;
        // How this network treats the connection (docs/59-blocked-networks.md).
        let mut ways = nuvira_transport::ways::Ways::default();
        loop {
            // Back to UDP the app keeps showing the computer reachable meanwhile, and on
            // a network that cuts the connections it keeps saying so.
            if !std::mem::take(&mut back_to_udp) && !ways.told() {
                let _ = ctx.events.send(AgentEvent::Connecting);
            }
            let expected =
                opts.server_key.or_else(|| nuvira_transport::signal::known_server::get(&opts.server_name));
            let mut online = None;
            let result = signal_loop(
                &ctx,
                &opts,
                &identity,
                server,
                expected,
                &mut server_commands,
                &mut ways,
                &mut online,
            )
            .await;
            let wait = match result {
                Ok(()) => return Ok(()),
                Err(_) if ctx.elevation.as_ref().is_some_and(|e| e.replaced()) => {
                    info!("the agent that runs as administrator took the ID on the server");
                    if let Some(e) = &ctx.elevation {
                        e.not_replaced().await;
                    }
                    continue;
                }
                Err(_) if SUCCEEDED.load(Ordering::Relaxed) => {
                    info!("the next agent took the ID on the server: no registration again");
                    std::future::pending().await
                }
                Err(e) if e.is::<signalling::BackToUdp>() => {
                    back_to_udp = true;
                    ways.back_to_udp();
                    continue;
                }
                Err(e) => {
                    let next = ways.after(online, &e);
                    let why = if next.blocked { " (this network keeps cutting it)" } else { "" };
                    warn!(
                        "connection with nuvira-server lost: {e:#}{why}; retrying in {} s",
                        next.wait.as_secs()
                    );
                    let reason = match next.blocked {
                        true => nuvira_transport::ways::BLOCKED.to_string(),
                        // The server had answered and the network dropped: nothing to
                        // check in the settings, "not connected" says it all (the
                        // error is in the log).
                        false if online.is_some() && nuvira_transport::signal::is_unreachable(&e) => {
                            String::new()
                        }
                        false => format!("{e:#}"),
                    };
                    let _ = ctx.events.send(AgentEvent::Offline { reason });
                    next.wait
                }
            };
            tokio::time::sleep(wait).await;
        }
    };
    let handed_over = async {
        match &ctx.elevation {
            Some(e) => e.handed_over().await,
            None => std::future::pending().await,
        }
    };
    // Never on the other systems: their services follow the session in front.
    #[cfg(target_os = "macos")]
    let gone_behind = behind::gone(&ctx.config);
    #[cfg(not(target_os = "macos"))]
    let gone_behind = std::future::pending::<()>();
    tokio::select! {
        r = serve => r.map(|()| Served::Over),
        () = gone_behind => {
            leave(&ctx, ending::AGENT_RESTARTING).await;
            #[cfg(target_os = "macos")]
            return Ok(Served::Behind);
            #[cfg(not(target_os = "macos"))]
            Ok(Served::Over)
        }
        // The app closed its side: the agent ends (signal_loop did it when connected).
        () = pump => Ok(Served::Over),
        key = LEAVE.asked() => {
            leave(&ctx, key).await;
            LEAVE.done.notify_one();
            Ok(Served::Over)
        }
        link = handed_over => {
            leave(&ctx, ending::AGENT_RESTARTING).await;
            Ok(Served::HandedOver(link))
        }
    }
}

/// The local network's part of an agent ([`lan::run`]), ended with the future
/// of [`serve_via_server`] that started it: the task is aborted, the listeners
/// closed (their accept tasks end with them) and the announcement withdrawn.
/// After [`leave`] there is nothing left to do but abort the task.
struct LanGuard {
    ctx: Arc<SessionContext>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LanGuard {
    fn drop(&mut self) {
        self.task.abort();
        let listeners = std::mem::take(&mut *self.ctx.lan_listeners.lock().expect("lan listeners"));
        for endpoint in &listeners {
            endpoint.close(0u32.into(), b"agent stopped");
        }
        let announcer = self.ctx.lan_announcer.lock().expect("lan announcer").take();
        if !listeners.is_empty() || announcer.is_some() {
            info!("the agent stops: its part on the local network goes with it");
        }
        if let Some(a) = announcer
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(a.withdraw(LAN_WITHDRAW_WAIT));
        }
    }
}

/// State shared between the signalling loop and the session in progress.
pub(crate) mod stats;

struct SessionContext {
    config: AgentConfig,
    /// Temporary password, shown to the person at the PC.
    password: Arc<Mutex<String>>,
    permanent: Option<String>,
    confirm: bool,
    /// Requests waiting for the answer of the person at the PC, by session.
    pending: Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>,
    events: mpsc::UnboundedSender<AgentEvent>,
    /// Chat towards the viewer of the session in progress.
    chat: Mutex<Option<mpsc::UnboundedSender<String>>>,
    /// Sessions whose viewer authenticated and that have not ended: one at most
    /// ([`Gate::claim`]); guests are not counted. Other viewers are refused (or
    /// join, see `shared`) while it is not 0.
    busy: AtomicU32,
    /// Sessions routed here (not guests) that have not ended, authenticated or not:
    /// at most [`MAX_PENDING_SESSIONS`] are let in while none is `busy`.
    attempts: AtomicU32,
    /// Held while a session claims `busy` and while a session ends: the app never
    /// hears of an attempt ending after another viewer's session started. Holds
    /// the device key of the viewer whose session is the one in progress, when
    /// it is known (the server's word, or the key of a direct connection): the
    /// same viewer back on the local network while that session is closing is
    /// told so (`lan`), not that the computer is busy.
    claims: Mutex<Option<nuvira_transport::identity::PublicKey>>,
    /// Viewer the agent is waiting for (its connection not open yet) and how to stop
    /// waiting: a new request from the same viewer (window closed while connecting,
    /// then reopened) replaces the attempt instead of finding the PC busy.
    waiting: Mutex<Option<(String, Arc<Notify>)>>,
    end_session: Notify,
    /// The agent is leaving ([`LEAVE`]) with this close reason: `end_session`
    /// then ends the sessions for it, not as the person at the PC's end.
    leaving: Mutex<Option<&'static str>>,
    /// How each viewer's last session ended: an automatic reopen after a normal end
    /// is refused (`Hello.reopen`, see `reopen`).
    ends: reopen::Ends,
    /// The viewers whose session is in progress, and when each was last heard.
    hosts: reopen::Hosts,
    /// Rules of the server (confirmation always, no files, no clipboard).
    policy: Mutex<nuvira_proto::v1::Policy>,
    /// Who may connect by the console's lists of the server (NuviraHub Pro, A1),
    /// for direct connections on the local network (the server checks the sessions
    /// it routes): `None` without a list ([`lan::set_console_access`]).
    console_access: Mutex<Option<nuvira_proto::v1::ConsoleAccess>>,
    /// Ticket of the open support request: whoever presents it in a session is
    /// treated as the technician who took it, and still has to be accepted.
    support_ticket: Mutex<Option<String>>,
    /// The support request sent with that ticket: sent again after reconnecting to
    /// the server (a network cut, the server restarted), while the ticket is open.
    support_request: Mutex<Option<nuvira_proto::v1::SupportRequest>>,
    /// The person at the PC allows privacy mode ([`AgentCommand::AllowPrivacy`]).
    allow_privacy: AtomicBool,
    /// The person at the PC allows the remote terminal ([`AgentCommand::AllowTerminal`]).
    allow_terminal: AtomicBool,
    /// The person at the PC allows TCP tunnels ([`AgentCommand::AllowTunnel`]).
    allow_tunnel: AtomicBool,
    /// The person at the PC allows remote printing ([`AgentCommand::AllowPrint`]).
    allow_print: AtomicBool,
    /// The person at the PC allows recordings ([`AgentCommand::AllowRecording`]).
    allow_recording: AtomicBool,
    /// The person at the PC allows the system tools ([`AgentCommand::AllowSystemTools`]).
    allow_system_tools: AtomicBool,
    /// The person at the PC lets technicians ask for the camera ([`AgentCommand::AllowCamera`]).
    allow_camera: AtomicBool,
    /// Questions about the camera waiting for the person's answer ([`AgentCommand::RespondCamera`]).
    camera_pending: camera::Pending,
    /// Saved credentials (S6): the sessions that take them, the answers to the server.
    credentials: credentials::Hub,
    /// See [`ServerOptions::app`].
    app: bool,
    /// The person at the PC lets the computer be announced on the local network
    /// ([`AgentCommand::LanVisible`]).
    allow_lan: AtomicBool,
    /// Optional modules of the server (NuviraHub Pro), from the registration.
    features: Mutex<Vec<String>>,
    /// See [`ServerOptions::unattended`].
    unattended: bool,
    /// A restart of the computer is under way (since then): new sessions are
    /// refused until the agent ends, so that a viewer waiting to reconnect finds the
    /// computer restarted. After [`RESTART_GIVEN_UP`] the restart did not happen
    /// (on macOS an app with unsaved work can stop it) and sessions are accepted again.
    restarting: Mutex<Option<Instant>>,
    /// Windows: the computer restarts or shuts down from inside (`signout`): each
    /// session's control loop tells its viewer as after a restart it asked for
    /// (`RestartState`), so that it waits for the computer as long (see [`leave`]).
    computer_restarting: tokio::sync::watch::Sender<bool>,
    /// Switches of the session in progress ([`AgentCommand::Switch`]).
    switches: Mutex<Option<Arc<switches::Switches>>>,
    /// The session in progress, which other viewers can join ([`shared`]).
    shared: Mutex<Option<Arc<shared::Shared>>>,
    /// The last session was handed over to a guest, who connects again with this.
    handover: Mutex<Option<shared::Handover>>,
    /// The token of the session in progress, then of a session whose connection
    /// was lost, for reconnecting without asking again ([`resume`]).
    resume: Arc<resume::Resumes>,
    /// The person at the PC wants it locked when a session ends ([`AgentCommand::LockOnEnd`]).
    lock_on_end: AtomicBool,
    /// The viewer of the session in progress asked for the lock at the end (`SetLockOnEnd`).
    lock_asked: AtomicBool,
    /// Minutes without activity after which sessions end ([`AgentCommand::IdleMinutes`]).
    idle_minutes: AtomicU32,
    /// The person at the PC muted the technician's microphone (for the session in
    /// progress; [`AgentCommand::MuteMicrophone`]).
    mic_muted: tokio::sync::watch::Sender<bool>,
    /// Folder of the device key, where the rules of unattended access are ([`access`]).
    access_dir: PathBuf,
    /// Time step of the last two-factor code accepted: each code works once.
    last_code_step: AtomicU64,
    /// When the last wrong two-factor codes came.
    wrong_codes: Mutex<Vec<Instant>>,
    /// Wrong passwords, by viewer and in all ([`guesses`]).
    guesses: Mutex<guesses::Guesses>,
    /// End-of-session reports not given to the server yet ([`Reports`]).
    reports: Arc<Reports>,
    /// See [`Kept::only_resumed`].
    only_resumed: bool,
    /// Continuing as administrator, where this agent can ([`elevate`]).
    elevation: Option<Arc<elevate::Elevation>>,
    /// What the session in progress used besides the screen, for its report.
    usage: Arc<stats::Usage>,
    /// The ID on the server and the server's tag, for the local network ([`lan`]).
    lan_id: Mutex<Option<lan::LanId>>,
    /// Something [`lan::run`] depends on changed (setting, rules, ID).
    lan_wake: Notify,
    /// The listeners for direct connections on the local network ([`lan::run`]):
    /// an agent that leaves waits for their closes to go out ([`leave`]).
    lan_listeners: Mutex<Vec<quinn::Endpoint>>,
    /// The announcement on the local network ([`lan::run`]): an agent that leaves
    /// withdraws it and waits for the system to confirm it ([`leave`]).
    lan_announcer: Mutex<Option<nuvira_discovery::Announcer>>,
}

/// The end-of-session reports waiting for the connection to the server. They
/// outlive it: a session goes on while the server is unreachable (a network cut,
/// the server restarted), and its report is sent once the agent is registered
/// again; the server takes it for 48 hours.
pub(crate) struct Reports {
    tx: mpsc::UnboundedSender<nuvira_proto::v1::SessionReport>,
    /// Taken by the one connection to the server in use.
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<nuvira_proto::v1::SessionReport>>,
}

impl Default for Reports {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Reports { tx, rx: tokio::sync::Mutex::new(rx) }
    }
}

impl SessionContext {
    fn save_permissions(&self) {
        self.permissions().save();
    }

    /// The person's settings now.
    pub(crate) fn permissions(&self) -> Permissions {
        Permissions {
            privacy: self.allow_privacy.load(Ordering::Relaxed),
            terminal: self.allow_terminal.load(Ordering::Relaxed),
            tunnel: self.allow_tunnel.load(Ordering::Relaxed),
            print: self.allow_print.load(Ordering::Relaxed),
            recording: self.allow_recording.load(Ordering::Relaxed),
            system_tools: self.allow_system_tools.load(Ordering::Relaxed),
            camera: self.allow_camera.load(Ordering::Relaxed),
            lock_on_end: self.lock_on_end.load(Ordering::Relaxed),
            idle_minutes: self.idle_minutes.load(Ordering::Relaxed),
            lan: self.allow_lan.load(Ordering::Relaxed),
        }
    }
}

/// Request accepted by the server, waiting for the route.
struct Request {
    viewer_id: String,
    viewer_name: String,
    /// What this session may not do on top of the server's rules (Incoming.limits).
    limits: nuvira_proto::v1::Policy,
    /// It joins the session in progress ([`shared`]).
    join: bool,
    /// The viewer's account on the server, as the server checked its sign-in
    /// (Incoming.viewer_account, NuviraHub Pro); empty without one, and on the
    /// local network without the server.
    viewer_account: String,
}

/// See [`SessionContext::restarting`].
const RESTART_GIVEN_UP: Duration = Duration::from_secs(180);

/// Switch sides: the technician's computer shows its screen to the person at the
/// controlled one, inside the session already open (`nuvira_transport::nested`).
/// The one viewer that connects must give `password`; it gets the picture, the
/// keyboard and the mouse, nothing else (`reverse_policy`).
pub struct Reverse {
    pub password: String,
}

/// Switch sides, at the technician's: serves the one session of `endpoint` (on a
/// stream of the session in progress), with `reverse`'s password, until it ends.
pub async fn serve_reverse(endpoint: quinn::Endpoint, config: AgentConfig, reverse: Reverse) -> Result<()> {
    let incoming = tokio::time::timeout(Duration::from_secs(60), endpoint.accept())
        .await
        .context("the other computer did not open the window within 60 s")?
        .context("closed before the other computer connected")?;
    let conn = incoming.await.context("connection from the other computer")?;
    info!("switch sides: the other computer sees this screen");
    // Diagnosis (debug): the inner connection's state every 5 s.
    let watched = conn.clone();
    let stats = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let s = watched.stats();
            tracing::debug!(
                rtt_ms = s.path.rtt.as_millis() as u64,
                cwnd = s.path.cwnd,
                lost = s.path.lost_packets,
                sent = s.path.sent_packets,
                udp_tx = s.udp_tx.bytes,
                udp_rx = s.udp_rx.bytes,
                tx_blocked = s.frame_tx.stream_data_blocked,
                tx_data_blocked = s.frame_tx.data_blocked,
                rx_max_stream_data = s.frame_rx.max_stream_data,
                rx_max_data = s.frame_rx.max_data,
                "switch sides: inner connection"
            );
        }
    });
    let result = match control_channel(&conn).await {
        Ok(streams) => session(conn.clone(), streams, &config, None, Some(&reverse)).await,
        Err(e) => Err(e),
    };
    stats.abort();
    conn.close(0u32.into(), &close_reason(&result));
    endpoint.close(0u32.into(), b"");
    info!("switch sides: ended");
    // The window closed by the person there is how it normally ends.
    normal_end(result)
}

fn control(msg: Msg) -> ControlMessage {
    ControlMessage { msg: Some(msg) }
}

/// What the viewer may do: what the session has, less what is switched off.
mod pointer;
pub(crate) use pointer::{Sender as PointerSender, plain_guest};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_allowed_unless_said_otherwise() {
        assert!(serde_json::from_str::<Permissions>("{}").unwrap().privacy);
        assert!(!serde_json::from_str::<Permissions>(r#"{"privacy":false}"#).unwrap().privacy);
    }

    /// The remote camera: allowed until the person says otherwise (they are
    /// asked at every view anyway); an older permissions.json has no field.
    #[test]
    fn camera_allowed_unless_said_otherwise() {
        assert!(serde_json::from_str::<Permissions>(r#"{"privacy":true}"#).unwrap().camera);
        assert!(!serde_json::from_str::<Permissions>(r#"{"camera":false}"#).unwrap().camera);
        let saved = serde_json::to_string(&Permissions::load()).unwrap_or_default();
        assert!(saved.contains(r#""camera":"#), "{saved}");
    }

    #[test]
    fn passwords_are_dictatable() {
        let p = random_password();
        assert_eq!(p.len(), 8);
        assert!(p.chars().all(|c| !"01lIoO".contains(c)));
        assert!(same_secret(&p, &p.clone()));
        assert!(!same_secret(&p, "abcdefgh") || p == "abcdefgh");
        assert!(!same_secret("abc", "abcd"));
    }

    /// The sign-in screen's agent (`--signin-screen`, root at a Linux greeter):
    /// no files and no shell, refused as on Windows without a user signed in.
    /// The flag holds for the whole process, so the checks run in a child process
    /// of this test (the other tests of this one go on without it).
    #[test]
    fn the_signin_screen_has_no_files_nor_terminal() {
        const CHILD: &str = "NUVIRA_TEST_SIGNIN_SCREEN_CHILD";
        const NAME: &str = "tests::the_signin_screen_has_no_files_nor_terminal";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads", "1"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "the checks in the child process failed");
            return;
        }
        let no_user = |r: Result<()>| r.err().map(|e| format!("{e:#}"));
        assert_eq!(no_user(fsops::run_as_user(|| Ok(()))), None, "a user's agent acts as itself");
        set_signin_screen();
        assert!(at_signin_screen());
        let wrote = std::sync::atomic::AtomicBool::new(false);
        let refused = fsops::run_as_user(|| {
            wrote.store(true, Ordering::Relaxed);
            Ok(())
        });
        assert_eq!(no_user(refused).as_deref(), Some("@agent.no_user"));
        assert!(!wrote.load(Ordering::Relaxed), "nothing done as the agent's own account");
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let listed = rt.block_on(fsops::as_user(|| Ok(())));
        assert_eq!(no_user(listed).as_deref(), Some("@agent.no_user"), "file manager");
        #[cfg(not(windows))]
        assert_eq!(no_user(files::downloads_dir().map(|_| ())).as_deref(), Some("@agent.no_user"));
        assert_eq!(no_user(pty::spawn(80, 24).map(|_| ())).as_deref(), Some("@agent.no_user"), "terminal");
    }

    #[test]
    fn synthetic_spec() {
        assert_eq!(parse_synthetic("1280x720@30").unwrap(), (1280, 720, 30));
        assert_eq!(parse_synthetic("640x480").unwrap(), (640, 480, 60));
        assert!(parse_synthetic("abc").is_err());
    }
}
