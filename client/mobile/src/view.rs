//! The phone as a viewer: it connects to a computer by its ID through the server
//! (directly when the networks allow it, otherwise through the relay or its
//! WebSocket), gives the password, receives the screen and sends touches, keys and
//! text, as the desktop viewer does (`client/viewer/src/net`).
//!
//! The frames go to Swift as they come (VideoToolbox decodes them, in AVCC with the
//! parameter sets apart: [`crate::annexb::to_avcc`]); the rest as JSON events
//! ([`ViewEvent`]). The pointer is drawn into the picture by the computer (no
//! `Hello.cursor`). Not here yet: files, clipboard, sound, reconnection after a
//! network loss, the local network without the server.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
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
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

use crate::annexb;
use crate::events::Sink;

/// The viewer's own device key (its own ID), apart from the share's: the share in
/// the extension stays registered while the app connects to a computer, as on the
/// desktop (`viewer.key` there too).
pub const KEY_FILE: &str = "viewer.key";

/// A connection lost (not ended by either side): the message key for the app.
pub const CONNECTION_LOST: &str = "@mobile.connection_lost";

/// How often the statistics go to the app.
const STATS_EVERY: Duration = Duration::from_secs(2);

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
    },
    /// The size of the picture changed (another screen, another resolution).
    Format { width: u32, height: u32 },
    /// The computer's screens; `current` is the one shown (65535: all of them).
    Displays { displays: Vec<Display>, current: u32 },
    /// A chat message from the person at the computer.
    Chat { text: String },
    /// Frames per second, kilobits per second, round trip and capture-to-arrival
    /// time of the last seconds.
    Stats { fps: f32, kbps: u32, rtt_ms: u32, latency_ms: u32 },
    /// The session ended (`reason`: a message key starting with '@', a text, or
    /// empty when the phone ended it).
    Ended { reason: String },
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
    sink: Sink,
    input: mpsc::UnboundedSender<InputEvent>,
    control: mpsc::UnboundedSender<Msg>,
    /// Waiting for the two-factor code ([`ViewEvent::CodeRequired`]).
    code: Mutex<Option<oneshot::Sender<String>>>,
    pub stop: watch::Sender<bool>,
}

/// The other ends of the [`View`]'s channels, for [`run`].
pub struct Channels {
    input: mpsc::UnboundedReceiver<InputEvent>,
    control: mpsc::UnboundedReceiver<Msg>,
}

impl View {
    pub fn new(sink: Sink) -> (Arc<View>, Channels) {
        let (input, input_rx) = mpsc::unbounded_channel();
        let (control, control_rx) = mpsc::unbounded_channel();
        let view = View { sink, input, control, code: Mutex::new(None), stop: watch::channel(false).0 };
        (Arc::new(view), Channels { input: input_rx, control: control_rx })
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
                format!("{e:#}")
            }
        },
    };
    info!(reason, "session ended");
    view.sink.send(ViewEvent::Ended { reason });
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
    channels: Channels,
    frames: FrameSink,
) -> Result<String> {
    let mut stop = view.stop.subscribe();
    view.sink.send(ViewEvent::Connecting);
    let (conn, direct) = tokio::select! {
        r = open(&request) => r?,
        () = stopped(&mut stop) => return Ok(String::new()),
    };
    let ended = tokio::select! {
        r = connected(view, &conn, direct, request, channels, frames) => r,
        () = stopped(&mut stop) => {
            close(&conn).await;
            return Ok(String::new());
        }
    };
    // Refused (password, code): the computer's reason.
    if let Err(e) = &ended
        && e.downcast_ref::<Denied>().is_some()
    {
        close(&conn).await;
        return ended.map(|()| String::new());
    }
    // A channel ended: the computer closed the connection (its reason may come a
    // moment after the channels ended), or the network was lost.
    let closed = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
    Ok(match closed {
        Ok(closed) => close_reason(&closed),
        Err(_) => {
            close(&conn).await;
            match ended {
                Err(e) => format!("{e:#}"),
                Ok(()) => String::new(),
            }
        }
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
    let (conn, path) = p2p::viewer_connect(&identity, &route).await?;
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

/// From the connection to its end: introductions, password, then the screen, the
/// input and the control channel until one of them ends.
async fn connected(
    view: &Arc<View>,
    conn: &nuvira_transport::Connection,
    direct: bool,
    Request { device_name, password, .. }: Request,
    channels: Channels,
    frames: FrameSink,
) -> Result<()> {
    let Channels { input: mut input_rx, control: mut control_rx } = channels;
    let (send, recv) = conn.open_bi().await?;
    let (mut ctrl_tx, mut ctrl_rx) = (FramedSend::new(send), FramedRecv::new(recv));
    ctrl_tx
        .send(&control(Msg::Hello(Hello {
            protocol_version: nuvira_proto::PROTOCOL_VERSION,
            device_name,
            // "ios" or "android" (the computer's session log shows it).
            os: std::env::consts::OS.into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            // The phone asks for the code itself (CodeRequired).
            two_factor: true,
            // The end by the person at the PC comes as "@agent.ended_at_computer".
            end_reason: true,
            ..Default::default()
        })))
        .await?;
    let Some(ControlMessage { msg: Some(Msg::Hello(agent)) }) = ctrl_rx.recv().await? else {
        bail!("the computer did not introduce itself");
    };
    if agent.password_required {
        if password.is_empty() {
            return Err(Denied("@viewer.password_required".into()).into());
        }
        let auth = Auth { password, ..Default::default() };
        ctrl_tx.send(&control(Msg::Auth(auth.clone()))).await?;
        let mut answer = ctrl_rx.recv().await?;
        if let Some(ControlMessage { msg: Some(Msg::CodeRequired(_)) }) = answer {
            info!("the computer asks for the two-factor code");
            let (tx, rx) = oneshot::channel();
            *view.code.lock().expect("code") = Some(tx);
            view.sink.send(ViewEvent::CodeRequired);
            let code = rx.await.unwrap_or_default();
            if code.is_empty() {
                return Err(Denied("@viewer.code_cancelled".into()).into());
            }
            ctrl_tx.send(&control(Msg::Auth(Auth { code, ..auth }))).await?;
            answer = ctrl_rx.recv().await?;
        }
        if let Some(ControlMessage { msg: Some(Msg::ConfirmationPending(p)) }) = answer {
            info!("waiting for the person at the computer to accept");
            view.sink.send(ViewEvent::Pending { timeout_s: p.timeout_s });
            answer = ctrl_rx.recv().await?;
        }
        match answer {
            Some(ControlMessage { msg: Some(Msg::AuthResult(r)) }) if r.ok => {}
            Some(ControlMessage { msg: Some(Msg::AuthResult(r)) }) => return Err(Denied(r.message).into()),
            _ => bail!("no answer to the password"),
        }
    }
    let Some(ControlMessage { msg: Some(Msg::VideoFormat(format)) }) = ctrl_rx.recv().await? else {
        bail!("missing video format");
    };
    info!(agent = agent.device_name, os = agent.os, w = format.width, h = format.height, direct, "connected");
    view.sink.send(ViewEvent::Connected {
        agent: agent.device_name.clone(),
        os: agent.os.clone(),
        direct,
        width: format.width,
        height: format.height,
        text: agent.text,
        // Older agents send no system: they are all Windows. A Windows agent not
        // started by the service says it cannot.
        secure_attention: (agent.os.is_empty() || agent.os == "windows") && !agent.no_secure_attention,
    });
    let mut input_tx = FramedSend::new(conn.open_uni().await?);
    // An empty event: the computer sees the stream only with its first bytes.
    input_tx.send(&InputEvent::default()).await?;
    let mut video_rx = FramedRecv::new(conn.accept_uni().await?);
    // Touches made before the session started are not sent late.
    while input_rx.try_recv().is_ok() {}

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
                    view.sink.send(event);
                    last = (Instant::now(), frames, bytes);
                }
                msg = control_rx.recv() => match msg {
                    Some(msg) => ctrl_tx.send(&control(msg)).await?,
                    None => return anyhow::Ok(()),
                },
                msg = ctrl_rx.recv::<ControlMessage>() => match msg? {
                    Some(ControlMessage { msg: Some(msg) }) => agent_message(view, &numbers, msg),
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

fn agent_message(view: &View, numbers: &Numbers, msg: Msg) {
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
        Msg::Displays(d) => view.sink.send(ViewEvent::Displays {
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
        Msg::VideoFormat(f) => view.sink.send(ViewEvent::Format { width: f.width, height: f.height }),
        Msg::Chat(chat) => view.sink.send(ViewEvent::Chat { text: chat.text }),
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
