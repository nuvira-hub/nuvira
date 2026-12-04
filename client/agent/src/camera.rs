//! Remote camera (S5 in nuvira-pro docs/internal/50, view only): the viewer opens
//! a bidirectional stream with `StreamOpen.camera`; the agent asks the person at
//! the computer every time (nothing is remembered), then answers with one
//! `CameraAnswer` and, when allowed, writes length-delimited `VideoFrame`s (H.264,
//! a keyframe first) until either side closes the stream. The viewer may write
//! `CameraControl`s: another camera (a new `CameraAnswer`, then its frames, no
//! new question) or a keyframe.
//!
//! Refused without asking: no camera, no app at the computer to ask, a guest of
//! a shared session, a session without the confirmation step or without the
//! screen ("unavailable"); the setting of the person at the PC ("disabled"); the
//! server's rule ("rules"); the session's switch ("switched_off"). A second view
//! in the same session while one is open: "busy". The person's answer:
//! "not_accepted", "no_answer" (30 s), "no_app" (the app closed meanwhile).
//!
//! The pictures come from `nuvira_camera` (BGRA) and are encoded with OpenH264
//! in software (about 800 kbit/s, not competing with the screen's hardware
//! encoder), on a thread of their own. On Windows the service's agent runs as
//! SYSTEM: the camera is then opened by this program started as the signed-in
//! person (`--camera-helper`, see `camera_user`), so that Windows' privacy
//! switch is respected and the use is listed under the person's name; the
//! helper speaks the small protocol of [`write_msg`] on its standard input and
//! output. Elsewhere the agent already runs as the person: in-process.

use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use nuvira_codec::{BgraImage, EncoderSettings, VideoEncoder};
use nuvira_proto::v1::{CameraAnswer, CameraControl, CameraOpen, VideoFrame, camera_control};
use nuvira_transport::{FramedRecv, FramedSend};
use prost::Message;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::AgentEvent;
use crate::stats::Usage;

/// Largest message the viewer may send on the stream (`CameraControl`s are a few bytes).
pub(crate) const CONTROL_LIMIT: usize = 1024;
/// How long the person at the PC has to answer.
pub(crate) const ASK_TIMEOUT: Duration = crate::CONFIRM_TIMEOUT;
/// How often a view checks that it is still allowed (the server's rules, the
/// setting of the person at the PC).
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(2);

/// What is asked when the viewer says 0: 1280x720 at 15 frames per second.
const DEFAULT_WIDTH: u32 = 1280;
const DEFAULT_HEIGHT: u32 = 720;
const DEFAULT_FPS: u32 = 15;
/// At most (whatever the viewer asks): 1080p at 30 frames per second.
const MAX_WIDTH: u32 = 1920;
const MAX_HEIGHT: u32 = 1080;
const MAX_FPS: u32 = 30;
/// Bitrate of the camera's H.264.
const BITRATE: u32 = 800_000;
/// A keyframe at least this often (a viewer that lost one is back quickly).
const KEYFRAME_EVERY: Duration = Duration::from_secs(4);
/// Longest wait for one picture before looking at the viewer's controls again.
const FRAME_WAIT: Duration = Duration::from_millis(250);
/// Encoded pictures waiting to be sent: a slow network holds the capture back
/// instead of piling frames up (H.264 frames cannot be dropped).
const OUT_QUEUE: usize = 4;

pub(crate) const NOT_ACCEPTED: &str = "@agent.camera_not_accepted";
pub(crate) const NO_ANSWER: &str = "@agent.camera_no_answer";
pub(crate) const NO_APP: &str = "@agent.camera_no_app";
pub(crate) const DISABLED: &str = "@agent.camera_disabled";
pub(crate) const RULES: &str = "@agent.camera_rules";
pub(crate) const SWITCHED_OFF: &str = "@agent.camera_switched_off";
pub(crate) const UNAVAILABLE: &str = "@agent.camera_unavailable";
pub(crate) const BUSY: &str = "@agent.camera_busy";
/// Followed by ": <English detail>".
pub(crate) const FAILED: &str = "@agent.camera_failed";

/// Why the camera is refused before the person is asked, if it is: a session
/// that cannot have it (no camera, nobody to ask, a guest, without the screen,
/// switch sides), the server's rules, the setting of the person at the PC, the
/// session's switch.
pub(crate) fn refusal(
    unavailable: bool,
    rules: bool,
    allowed: bool,
    switched_on: bool,
) -> Option<&'static str> {
    if unavailable {
        Some(UNAVAILABLE)
    } else if rules {
        Some(RULES)
    } else if !allowed {
        Some(DISABLED)
    } else if !switched_on {
        Some(SWITCHED_OFF)
    } else {
        None
    }
}

/// The computer has at least one camera (listed on a blocking thread, at most a
/// few seconds). On Windows the service's agent (SYSTEM) lists them itself:
/// Media Foundation's enumeration works there; only opening one is done as the
/// person.
pub(crate) async fn any_camera() -> bool {
    let listed = tokio::task::spawn_blocking(|| !nuvira_camera::list().is_empty());
    matches!(tokio::time::timeout(Duration::from_secs(3), listed).await, Ok(Ok(true)))
}

// ---------------------------------------------------------------------------
// The question to the person at the PC.

/// The answer of the person at the PC ([`crate::AgentCommand::RespondCamera`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reply {
    Allow,
    Refuse,
    /// No app to ask any more (closed while the question was shown).
    NoApp,
}

/// Questions waiting for the person's answer, by request ID.
pub(crate) type Pending = Arc<Mutex<HashMap<String, oneshot::Sender<Reply>>>>;

/// Gives the person's answer to the question `request_id`, if it is still waiting.
pub(crate) fn respond(pending: &Pending, request_id: &str, reply: Reply) -> bool {
    match pending.lock().expect("camera requests").remove(request_id) {
        Some(tx) => tx.send(reply).is_ok(),
        None => false,
    }
}

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

/// How to ask the person at the PC (the app shows the question).
#[derive(Clone)]
pub(crate) struct Consent {
    pub(crate) events: mpsc::UnboundedSender<AgentEvent>,
    pub(crate) pending: Pending,
    pub(crate) session_id: String,
    pub(crate) viewer_id: String,
    pub(crate) viewer_name: String,
    pub(crate) timeout: Duration,
}

/// A question shown: withdrawn however the wait ends (answered, no answer, the
/// viewer gave up, switched off).
struct Asked<'a> {
    consent: &'a Consent,
    request_id: String,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        self.consent.pending.lock().expect("camera requests").remove(&self.request_id);
        let request_id = std::mem::take(&mut self.request_id);
        let _ = self.consent.events.send(AgentEvent::CameraRequestClosed { request_id });
    }
}

impl Consent {
    /// Asks the person at the PC: `Ok` when they allow it, otherwise the reason ("@key").
    pub(crate) async fn ask(&self) -> Result<(), &'static str> {
        let n = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        let request_id = format!("{}.camera.{n}", self.session_id);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("camera requests").insert(request_id.clone(), tx);
        let request = AgentEvent::CameraRequest {
            request_id: request_id.clone(),
            session_id: self.session_id.clone(),
            viewer_id: self.viewer_id.clone(),
            viewer_name: self.viewer_name.clone(),
        };
        let _asked = Asked { consent: self, request_id };
        if self.events.send(request).is_err() {
            return Err(NO_APP);
        }
        info!(viewer = self.viewer_name, "camera: asking the person at the PC");
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(Reply::Allow)) => {
                info!("camera: allowed by the person at the PC");
                Ok(())
            }
            Ok(Ok(Reply::Refuse)) => {
                info!("camera: not allowed by the person at the PC");
                Err(NOT_ACCEPTED)
            }
            Ok(Ok(Reply::NoApp)) => {
                info!("camera: no app open to ask the person at the PC");
                Err(NO_APP)
            }
            _ => {
                info!("camera: no answer from the person at the PC");
                Err(NO_ANSWER)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Capture and encoding (blocking, on a thread of their own).

/// From the viewer, during a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    /// Another camera (index in `CameraAnswer.devices`).
    Device(u32),
    Keyframe,
}

impl Control {
    pub(crate) fn of(control: CameraControl) -> Option<Control> {
        match control.kind? {
            camera_control::Kind::Device(device) => Some(Control::Device(device)),
            camera_control::Kind::Keyframe(true) => Some(Control::Keyframe),
            camera_control::Kind::Keyframe(false) => None,
        }
    }

#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
    fn message(self) -> CameraControl {
        let kind = match self {
            Control::Device(device) => camera_control::Kind::Device(device),
            Control::Keyframe => camera_control::Kind::Keyframe(true),
        };
        CameraControl { kind: Some(kind) }
    }
}

/// What the capture gives, in order, for the stream.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Out {
    Answer(CameraAnswer),
    Frame(VideoFrame),
}

/// The cameras of this computer: `nuvira_camera` ([`Real`]) or a fake in the tests.
pub(crate) trait Cameras: Send + 'static {
    type Open: OpenCamera;
    /// Their names, in the order the indexes refer to.
    fn list(&mut self) -> Vec<String>;
    fn open(&mut self, index: usize, req: nuvira_camera::Request)
    -> Result<Self::Open, nuvira_camera::Error>;
}

/// An open camera (light on until dropped).
pub(crate) trait OpenCamera {
    fn mode(&self) -> (u32, u32, u32);
    fn next_frame(&mut self, timeout: Duration)
    -> Result<Option<nuvira_camera::Frame>, nuvira_camera::Error>;
}

/// The cameras of this computer, as `nuvira_camera` sees them.
#[derive(Default)]
pub(crate) struct Real {
    infos: Vec<nuvira_camera::CameraInfo>,
}

impl Cameras for Real {
    type Open = nuvira_camera::Camera;

    fn list(&mut self) -> Vec<String> {
        self.infos = nuvira_camera::list();
        self.infos.iter().map(|c| c.name.clone()).collect()
    }

    fn open(
        &mut self,
        index: usize,
        req: nuvira_camera::Request,
    ) -> Result<Self::Open, nuvira_camera::Error> {
        let info = self.infos.get(index).ok_or(nuvira_camera::Error::NotFound)?;
        nuvira_camera::Camera::open(info, req)
    }
}

impl OpenCamera for nuvira_camera::Camera {
    fn mode(&self) -> (u32, u32, u32) {
        nuvira_camera::Camera::mode(self)
    }

    fn next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<nuvira_camera::Frame>, nuvira_camera::Error> {
        nuvira_camera::Camera::next_frame(self, timeout)
    }
}

/// What the viewer asked for, within the agent's limits (0: the default).
pub(crate) fn request(open: &CameraOpen) -> nuvira_camera::Request {
    let or = |value: u32, default: u32, max: u32| if value == 0 { default } else { value.min(max) };
    nuvira_camera::Request {
        max_width: or(open.max_width, DEFAULT_WIDTH, MAX_WIDTH),
        max_height: or(open.max_height, DEFAULT_HEIGHT, MAX_HEIGHT),
        fps: or(open.fps, DEFAULT_FPS, MAX_FPS),
    }
}

fn answer(
    devices: &[String],
    device: u32,
    error: Option<String>,
    (width, height, fps): (u32, u32, u32),
) -> Out {
    Out::Answer(CameraAnswer {
        ok: error.is_none(),
        error: error.unwrap_or_default(),
        devices: devices.to_vec(),
        device,
        width,
        height,
        fps,
    })
}

/// What the viewer's controls say to do next.
enum Next {
    Go,
    Switch(u32),
    Stop,
}

fn controls_now(controls: &std_mpsc::Receiver<Control>, keyframe: &mut bool) -> Next {
    loop {
        match controls.try_recv() {
            Ok(Control::Keyframe) => *keyframe = true,
            // Also the same one: the viewer waits for its answer.
            Ok(Control::Device(device)) => return Next::Switch(device),
            Err(std_mpsc::TryRecvError::Empty) => return Next::Go,
            Err(std_mpsc::TryRecvError::Disconnected) => return Next::Stop,
        }
    }
}

/// Opens the camera the viewer asked for and gives its answer, then its pictures
/// encoded, until `controls` is closed (the view ended) or `out` refuses one.
/// Switching camera gives a new answer, then the new camera's pictures (a
/// keyframe first). A camera that fails gives an answer with the error and ends.
pub(crate) fn capture<C: Cameras>(
    mut cameras: C,
    open: CameraOpen,
    controls: std_mpsc::Receiver<Control>,
    mut out: impl FnMut(Out) -> bool,
) {
    let req = request(&open);
    let devices = cameras.list();
    let mut device = open.device;
    let mut seq = 0u64;
    loop {
        if device as usize >= devices.len() {
            info!(device, cameras = devices.len(), "camera: not on this computer");
            out(answer(&devices, device, Some(UNAVAILABLE.into()), (0, 0, 0)));
            return;
        }
        let mut camera = match cameras.open(device as usize, req) {
            Ok(camera) => camera,
            Err(e) => {
                warn!(device, "camera not opened: {e:?}");
                out(answer(&devices, device, Some(e.to_string()), (0, 0, 0)));
                return;
            }
        };
        let mode = camera.mode();
        let settings = EncoderSettings { bitrate_bps: BITRATE, max_fps: mode.2.max(1), ltr: false };
        let mut encoder = match nuvira_codec::OpenH264Encoder::new(settings) {
            Ok(encoder) => encoder,
            Err(e) => {
                warn!("camera: encoder not started: {e:#}");
                out(answer(&devices, device, Some(format!("{FAILED}: encoder: {e}")), mode));
                return;
            }
        };
        if !out(answer(&devices, device, None, mode)) {
            return;
        }
        info!(device, width = mode.0, height = mode.1, fps = mode.2, "camera: shown");
        // A keyframe first, whatever the encoder decides.
        let (mut keyframe, mut started, mut last_keyframe) = (true, false, Instant::now());
        // Counts for the log every 5 s: pictures from the camera, waits with
        // none, pictures the encoder skipped, frames sent.
        let (mut got, mut waits, mut skipped, mut sent, mut counted) = (0u32, 0u32, 0u32, 0u32, Instant::now());
        let next = loop {
            if counted.elapsed() >= Duration::from_secs(5) {
                debug!(device, got, waits, skipped, sent, "camera: last 5 s");
                (got, waits, skipped, sent, counted) = (0, 0, 0, 0, Instant::now());
            }
            match controls_now(&controls, &mut keyframe) {
                Next::Go => {}
                Next::Switch(other) => break Some(other),
                Next::Stop => break None,
            }
            let frame = match camera.next_frame(FRAME_WAIT) {
                Ok(Some(frame)) => {
                    got += 1;
                    frame
                }
                // Nothing yet (a covered camera may send nothing): the controls again.
                Ok(None) => {
                    waits += 1;
                    continue;
                }
                Err(e) => {
                    warn!(device, "camera stopped: {e:?}");
                    out(answer(&devices, device, Some(e.to_string()), mode));
                    break None;
                }
            };
            if last_keyframe.elapsed() >= KEYFRAME_EVERY {
                keyframe = true;
            }
            let start = Instant::now();
            let image = BgraImage {
                width: frame.width,
                height: frame.height,
                stride: frame.stride,
                data: &frame.data,
            };
            let encoded = match encoder.encode(&image, keyframe) {
                Ok(Some(encoded)) => encoded,
                Ok(None) => {
                    skipped += 1;
                    continue;
                }
                Err(e) => {
                    warn!("camera: encoding failed: {e:#}");
                    out(answer(&devices, device, Some(format!("{FAILED}: encoding: {e}")), mode));
                    break None;
                }
            };
            if !encoded.keyframe && !started {
                keyframe = true;
                continue;
            }
            if encoded.keyframe {
                (keyframe, started, last_keyframe) = (false, true, Instant::now());
            }
            seq += 1;
            let frame = VideoFrame {
                seq,
                capture_us: frame.capture_us,
                encode_us: start.elapsed().as_micros() as u32,
                keyframe: encoded.keyframe,
                data: encoded.data,
                encoded_us: nuvira_proto::now_us(),
            };
            if !out(Out::Frame(frame)) {
                break None;
            }
            sent += 1;
        };
        // The light goes off before another camera (or the same one again) opens.
        drop(camera);
        match next {
            Some(other) => {
                info!(from = device, to = other, "camera: switched by the viewer");
                device = other;
            }
            None => return,
        }
    }
}

/// Where the pictures come from: the capture in this process, or (Windows
/// service) the helper started as the person.
pub(crate) trait Source: Send + Sync + 'static {
    /// Starts the capture: its answers and pictures come on the channel returned,
    /// which closes when it ends; it ends when `controls` is closed.
    fn start(&self, open: CameraOpen, controls: std_mpsc::Receiver<Control>) -> mpsc::Receiver<Out>;
}

/// The capture on a thread of this process, with the cameras `F` makes.
pub(crate) struct Local<F>(pub(crate) F);

impl<C: Cameras, F: Fn() -> C + Send + Sync + 'static> Source for Local<F> {
    fn start(&self, open: CameraOpen, controls: std_mpsc::Receiver<Control>) -> mpsc::Receiver<Out> {
        let cameras = (self.0)();
        let (tx, rx) = mpsc::channel(OUT_QUEUE);
        let spawned = std::thread::Builder::new()
            .name("camera".into())
            .spawn(move || capture(cameras, open, controls, |out| tx.blocking_send(out).is_ok()));
        if let Err(e) = spawned {
            warn!("camera thread not started: {e}");
        }
        rx
    }
}

/// The source of this agent: in-process, or as the person when it runs as SYSTEM
/// (Windows service).
pub(crate) fn real_source() -> Arc<dyn Source> {
    #[cfg(windows)]
    if nuvira_clipboard::running_as_system() {
        return Arc::new(crate::camera_user::AsUser);
    }
    Arc::new(Local(Real::default))
}

// ---------------------------------------------------------------------------
// The helper's protocol (Windows service): on its standard input one
// `CameraOpen` then `CameraControl`s; on its standard output `CameraAnswer`s and
// `VideoFrame`s, as `capture` gives them. Each message: its kind (1 byte), its
// length (4 bytes, little endian), the Protobuf message.

pub(crate) const PIPE_OPEN: u8 = 1;
pub(crate) const PIPE_CONTROL: u8 = 2;
pub(crate) const PIPE_ANSWER: u8 = 3;
pub(crate) const PIPE_FRAME: u8 = 4;

pub(crate) fn write_msg(w: &mut impl Write, kind: u8, msg: &impl Message) -> std::io::Result<()> {
    let body = msg.encode_to_vec();
    let mut head = [kind, 0, 0, 0, 0];
    head[1..].copy_from_slice(&(body.len() as u32).to_le_bytes());
    w.write_all(&head)?;
    w.write_all(&body)?;
    w.flush()
}

/// The next message, `None` at the end of the pipe.
pub(crate) fn read_msg(r: &mut impl Read) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > nuvira_proto::framing::MAX_MESSAGE_LEN {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("message of {len} bytes")));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok(Some((head[0], body)))
}

#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
fn invalid(e: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
}

pub(crate) fn write_out(w: &mut impl Write, out: &Out) -> std::io::Result<()> {
    match out {
        Out::Answer(answer) => write_msg(w, PIPE_ANSWER, answer),
        Out::Frame(frame) => write_msg(w, PIPE_FRAME, frame),
    }
}

/// An answer or a picture from the helper, `None` when it ended.
#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
pub(crate) fn read_out(r: &mut impl Read) -> std::io::Result<Option<Out>> {
    match read_msg(r)? {
        None => Ok(None),
        Some((PIPE_ANSWER, body)) => Ok(Some(Out::Answer(CameraAnswer::decode(&body[..]).map_err(invalid)?))),
        Some((PIPE_FRAME, body)) => Ok(Some(Out::Frame(VideoFrame::decode(&body[..]).map_err(invalid)?))),
        Some((kind, _)) => Err(invalid(format!("unknown message {kind}"))),
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
pub(crate) fn write_control(w: &mut impl Write, control: Control) -> std::io::Result<()> {
    write_msg(w, PIPE_CONTROL, &control.message())
}

/// The helper: reads what to open from `input`, captures with `cameras` and
/// writes the answers and pictures to `output`, until `input` closes (the view
/// ended) or `output` does (the agent went away).
pub(crate) fn helper_loop<C: Cameras>(
    cameras: C,
    mut input: impl Read + Send + 'static,
    mut output: impl Write,
) {
    let open = match read_msg(&mut input) {
        Ok(Some((PIPE_OPEN, body))) => match CameraOpen::decode(&body[..]) {
            Ok(open) => open,
            Err(e) => return warn!("camera helper: {e}"),
        },
        _ => return,
    };
    let (tx, rx) = std_mpsc::channel();
    let reading = std::thread::Builder::new().name("camera controls".into()).spawn(move || {
        while let Ok(Some((PIPE_CONTROL, body))) = read_msg(&mut input) {
            if let Some(control) = CameraControl::decode(&body[..]).ok().and_then(Control::of)
                && tx.send(control).is_err()
            {
                break;
            }
        }
    });
    if reading.is_err() {
        return;
    }
    capture(cameras, open, rx, |out| write_out(&mut output, &out).is_ok());
}

/// `--camera-helper` (hidden): started by the service's agent as the person
/// signed in (Windows, `camera_user`), with the pipes of [`helper_loop`].
pub fn helper_main() {
    helper_loop(Real::default(), std::io::stdin(), std::io::stdout().lock());
}

// ---------------------------------------------------------------------------
// The stream.

/// Sends on the camera stream.
pub(crate) trait Writer: Send {
    fn answer(&mut self, answer: &CameraAnswer) -> impl Future<Output = Result<()>> + Send;
    fn frame(&mut self, frame: &VideoFrame) -> impl Future<Output = Result<()>> + Send;
}

/// Receives the viewer's controls; `None` when it closed the stream.
pub(crate) trait Reader: Send {
    fn control(&mut self) -> impl Future<Output = Result<Option<CameraControl>>> + Send;
}

impl Writer for FramedSend {
    async fn answer(&mut self, answer: &CameraAnswer) -> Result<()> {
        self.send(answer).await
    }

    async fn frame(&mut self, frame: &VideoFrame) -> Result<()> {
        self.send(frame).await
    }
}

impl Reader for FramedRecv {
    async fn control(&mut self) -> Result<Option<CameraControl>> {
        self.recv().await
    }
}

/// What a camera stream of the session needs, the same for each one.
#[derive(Clone)]
pub(crate) struct Ctx {
    /// How to ask the person at the PC (`None`: nobody can be asked).
    pub(crate) consent: Option<Consent>,
    /// A view of this session is open: one at a time.
    pub(crate) busy: Arc<AtomicBool>,
    /// The app is told while the camera is seen ([`AgentEvent::Camera`]).
    pub(crate) events: Option<mpsc::UnboundedSender<AgentEvent>>,
    /// The session's report says the camera was seen.
    pub(crate) usage: Option<Arc<Usage>>,
    pub(crate) source: Arc<dyn Source>,
}

/// The one view of the session: freed when it ends.
struct Busy(Arc<AtomicBool>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

/// The app knows while the camera is seen.
struct Shown {
    events: Option<mpsc::UnboundedSender<AgentEvent>>,
    usage: Option<Arc<Usage>>,
    viewer_name: String,
    on: bool,
}

impl Shown {
    fn on(&mut self) {
        if std::mem::replace(&mut self.on, true) {
            return;
        }
        if let Some(usage) = &self.usage {
            usage.camera_shown();
        }
        if let Some(events) = &self.events {
            let _ = events.send(AgentEvent::Camera { on: true, viewer_name: self.viewer_name.clone() });
        }
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        if self.on {
            info!("camera: no longer shown");
            if let Some(events) = &self.events {
                let viewer_name = std::mem::take(&mut self.viewer_name);
                let _ = events.send(AgentEvent::Camera { on: false, viewer_name });
            }
        }
    }
}

/// Serves a camera stream (after its `StreamOpen`) until the viewer closes it,
/// `stop` ends (the person at the PC switched the camera off), `refused` says it
/// is no longer allowed (checked every `check_every`) or the camera ends. A
/// refusal is answered with its reason before the stream closes.
pub(crate) async fn serve<F: Future<Output = Option<&'static str>>>(
    (mut send, mut recv): (impl Writer, impl Reader),
    open: CameraOpen,
    ctx: Ctx,
    refused: impl Fn() -> F,
    stop: impl Future<Output = ()>,
    check_every: Duration,
) -> Result<()> {
    let refuse = |error: &str| CameraAnswer { error: error.into(), ..Default::default() };
    // The viewer's controls, read apart (a read cut in the middle would lose
    // part of a message); it ends when the viewer closes the stream.
    let (controls_tx, controls_rx) = std_mpsc::channel();
    let reader = async move {
        loop {
            match recv.control().await {
                Ok(Some(control)) => {
                    if let Some(control) = Control::of(control) {
                        let _ = controls_tx.send(control);
                    }
                }
                Ok(None) => return,
                Err(e) => return warn!("camera stream: {e:#}"),
            }
        }
    };
    tokio::pin!(reader);
    tokio::pin!(stop);

    if let Some(reason) = refused().await {
        info!(reason, "camera refused");
        return send.answer(&refuse(reason)).await;
    }
    if ctx.busy.swap(true, Ordering::Relaxed) {
        info!("camera refused: already shown in this session");
        return send.answer(&refuse(BUSY)).await;
    }
    let _busy = Busy(ctx.busy.clone());
    let Some(consent) = &ctx.consent else {
        return send.answer(&refuse(NO_APP)).await;
    };
    let asked = tokio::select! {
        asked = consent.ask() => asked,
        () = &mut reader => {
            info!("camera: the viewer gave up while the person was asked");
            return Ok(());
        }
        () = &mut stop => Err(SWITCHED_OFF),
    };
    if let Err(reason) = asked {
        return send.answer(&refuse(reason)).await;
    }
    // Allowed: still so after the wait?
    if let Some(reason) = refused().await {
        info!(reason, "camera refused after the question");
        return send.answer(&refuse(reason)).await;
    }

    let mut out = ctx.source.start(open, controls_rx);
    let mut shown = Shown {
        events: ctx.events.clone(),
        usage: ctx.usage.clone(),
        viewer_name: consent.viewer_name.clone(),
        on: false,
    };
    let mut check = tokio::time::interval(check_every);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    check.tick().await;
    loop {
        tokio::select! {
            biased;
            () = &mut stop => {
                info!("camera closed: switched off by the person at the PC");
                return send.answer(&refuse(SWITCHED_OFF)).await;
            }
            () = &mut reader => return Ok(()),
            next = out.recv() => match next {
                Some(Out::Answer(answer)) => {
                    send.answer(&answer).await?;
                    if !answer.ok {
                        return Ok(());
                    }
                    shown.on();
                }
                Some(Out::Frame(frame)) => send.frame(&frame).await?,
                None => {
                    info!("camera: the capture ended");
                    return Ok(());
                }
            },
            _ = check.tick() => {
                if let Some(reason) = refused().await {
                    info!(reason, "camera closed: no longer allowed");
                    return send.answer(&refuse(reason)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cameras of a fake computer: what was opened is noted.
    #[derive(Clone, Default)]
    struct Fake {
        names: Vec<String>,
        /// Opening fails with this.
        error: Option<nuvira_camera::Error>,
        /// Each camera fails after this many frames.
        frames: Option<usize>,
        opened: Arc<Mutex<Vec<usize>>>,
        /// Cameras open now.
        open_now: Arc<AtomicU64>,
    }

    struct FakeOpen {
        index: usize,
        sent: usize,
        frames: Option<usize>,
        open_now: Arc<AtomicU64>,
    }

    impl Drop for FakeOpen {
        fn drop(&mut self) {
            self.open_now.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn fake(n: usize) -> Fake {
        Fake { names: (0..n).map(|i| format!("Camera {i}")).collect(), ..Default::default() }
    }

    impl Cameras for Fake {
        type Open = FakeOpen;

        fn list(&mut self) -> Vec<String> {
            self.names.clone()
        }

        fn open(
            &mut self,
            index: usize,
            _req: nuvira_camera::Request,
        ) -> Result<FakeOpen, nuvira_camera::Error> {
            if let Some(e) = &self.error {
                return Err(e.clone());
            }
            if index >= self.names.len() {
                return Err(nuvira_camera::Error::NotFound);
            }
            self.opened.lock().unwrap().push(index);
            self.open_now.fetch_add(1, Ordering::Relaxed);
            Ok(FakeOpen { index, sent: 0, frames: self.frames, open_now: self.open_now.clone() })
        }
    }

    impl OpenCamera for FakeOpen {
        fn mode(&self) -> (u32, u32, u32) {
            // Each camera its own size: the answers tell them apart.
            (64 + 16 * self.index as u32, 48, 15)
        }

        fn next_frame(
            &mut self,
            _timeout: Duration,
        ) -> Result<Option<nuvira_camera::Frame>, nuvira_camera::Error> {
            if self.frames.is_some_and(|n| self.sent >= n) {
                return Err(nuvira_camera::Error::Failed("unplugged".into()));
            }
            self.sent += 1;
            std::thread::sleep(Duration::from_millis(5));
            let (width, height, _) = self.mode();
            let shade = (self.sent * 7 % 255) as u8;
            Ok(Some(nuvira_camera::Frame {
                width,
                height,
                stride: width as usize * 4,
                data: vec![shade; (width * height * 4) as usize],
                capture_us: nuvira_proto::now_us(),
            }))
        }
    }

    #[test]
    fn refusals_in_order() {
        assert_eq!(refusal(false, false, true, true), None);
        assert_eq!(refusal(true, true, false, false), Some(UNAVAILABLE));
        assert_eq!(refusal(false, true, false, false), Some(RULES));
        assert_eq!(refusal(false, false, false, false), Some(DISABLED));
        assert_eq!(refusal(false, false, true, false), Some(SWITCHED_OFF));
    }

    #[test]
    fn requests_within_limits() {
        let r = request(&CameraOpen::default());
        assert_eq!((r.max_width, r.max_height, r.fps), (1280, 720, 15));
        let r = request(&CameraOpen { device: 1, max_width: 640, max_height: 480, fps: 10 });
        assert_eq!((r.max_width, r.max_height, r.fps), (640, 480, 10));
        let r = request(&CameraOpen { device: 0, max_width: 7680, max_height: 4320, fps: 120 });
        assert_eq!((r.max_width, r.max_height, r.fps), (1920, 1080, 30));
    }

    #[test]
    fn controls_from_the_viewer() {
        let device = CameraControl { kind: Some(camera_control::Kind::Device(2)) };
        assert_eq!(Control::of(device), Some(Control::Device(2)));
        assert_eq!(Control::Device(2).message(), device);
        assert_eq!(Control::of(Control::Keyframe.message()), Some(Control::Keyframe));
        assert_eq!(Control::of(CameraControl { kind: Some(camera_control::Kind::Keyframe(false)) }), None);
        assert_eq!(Control::of(CameraControl::default()), None);
    }

    /// Runs `capture` on its own thread; `outs` gets what it gives.
    fn run(cameras: Fake, open: CameraOpen) -> (std_mpsc::Sender<Control>, std_mpsc::Receiver<Out>) {
        let (ctl_tx, ctl_rx) = std_mpsc::channel();
        let (out_tx, out_rx) = std_mpsc::channel();
        std::thread::spawn(move || capture(cameras, open, ctl_rx, |out| out_tx.send(out).is_ok()));
        (ctl_tx, out_rx)
    }

    fn next(outs: &std_mpsc::Receiver<Out>) -> Out {
        outs.recv_timeout(Duration::from_secs(10)).expect("the capture gave nothing")
    }

    fn next_answer(outs: &std_mpsc::Receiver<Out>) -> CameraAnswer {
        loop {
            if let Out::Answer(answer) = next(outs) {
                return answer;
            }
        }
    }

    fn next_frame(outs: &std_mpsc::Receiver<Out>) -> VideoFrame {
        match next(outs) {
            Out::Frame(frame) => frame,
            other => panic!("not a frame: {other:?}"),
        }
    }

    #[test]
    fn answer_then_frames_keyframe_first() {
        let cameras = fake(2);
        let open_now = cameras.open_now.clone();
        let (controls, outs) = run(cameras.clone(), CameraOpen::default());
        let answer = next_answer(&outs);
        assert!(answer.ok, "{answer:?}");
        assert_eq!(answer.devices, ["Camera 0", "Camera 1"]);
        assert_eq!((answer.device, answer.width, answer.height, answer.fps), (0, 64, 48, 15));
        let first = next_frame(&outs);
        assert!(first.keyframe && !first.data.is_empty());
        assert_eq!(first.seq, 1);
        assert!(first.encoded_us >= first.capture_us);
        let second = next_frame(&outs);
        assert_eq!(second.seq, 2);
        // A keyframe when the viewer asks for one.
        let mut keyframe = false;
        controls.send(Control::Keyframe).unwrap();
        for _ in 0..5 {
            if next_frame(&outs).keyframe {
                keyframe = true;
                break;
            }
        }
        assert!(keyframe, "no keyframe after the viewer asked");
        // The view ends: the camera is closed.
        drop(controls);
        while outs.recv_timeout(Duration::from_secs(10)).is_ok() {}
        assert_eq!(open_now.load(Ordering::Relaxed), 0);
        assert_eq!(*cameras.opened.lock().unwrap(), [0]);
    }

    /// Another camera: a new answer, then its pictures from a keyframe, without
    /// the first one staying open.
    #[test]
    fn device_switch() {
        let cameras = fake(2);
        let (controls, outs) = run(cameras.clone(), CameraOpen::default());
        assert!(next_answer(&outs).ok);
        next_frame(&outs);
        controls.send(Control::Device(1)).unwrap();
        let answer = next_answer(&outs);
        assert!(answer.ok);
        assert_eq!((answer.device, answer.width), (1, 80));
        let first = next_frame(&outs);
        assert!(first.keyframe, "the new camera starts with a keyframe");
        assert!(cameras.open_now.load(Ordering::Relaxed) <= 1);
        // A camera that is not there: the error, then the end.
        controls.send(Control::Device(5)).unwrap();
        let answer = next_answer(&outs);
        assert_eq!((answer.ok, answer.error.as_str()), (false, UNAVAILABLE));
        while outs.recv_timeout(Duration::from_secs(10)).is_ok() {}
        assert_eq!(*cameras.opened.lock().unwrap(), [0, 1]);
        assert_eq!(cameras.open_now.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn camera_errors_are_answers() {
        // None at all.
        let (_controls, outs) = run(fake(0), CameraOpen::default());
        let answer = next_answer(&outs);
        assert_eq!((answer.ok, answer.error.as_str()), (false, UNAVAILABLE));
        assert!(outs.recv_timeout(Duration::from_secs(10)).is_err(), "nothing after the error");
        // Busy, blocked, failed: as the crate says.
        for (error, key) in [
            (nuvira_camera::Error::Busy, "@agent.camera_busy"),
            (nuvira_camera::Error::Blocked, "@agent.camera_blocked"),
            (nuvira_camera::Error::Failed("x".into()), "@agent.camera_failed: x"),
        ] {
            let cameras = Fake { error: Some(error), ..fake(1) };
            let (_controls, outs) = run(cameras, CameraOpen::default());
            let answer = next_answer(&outs);
            assert_eq!((answer.ok, answer.error.as_str(), answer.devices.len()), (false, key, 1));
        }
        // Unplugged during the view: an answer with the error after the frames.
        let cameras = Fake { frames: Some(3), ..fake(1) };
        let (_controls, outs) = run(cameras, CameraOpen::default());
        assert!(next_answer(&outs).ok);
        let answer = next_answer(&outs);
        assert_eq!((answer.ok, answer.error.as_str()), (false, "@agent.camera_failed: unplugged"));
    }

    /// A pipe that, once its bytes are read, stays open until the sender is dropped.
    struct Held(std::io::Cursor<Vec<u8>>, std_mpsc::Receiver<()>);

    impl Read for Held {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            if n == 0 {
                let _ = self.1.recv();
            }
            Ok(n)
        }
    }

    /// The helper's pipes: what goes in comes out, and its capture is the same.
    #[test]
    fn helper_protocol() {
        let mut input = Vec::new();
        let open = CameraOpen { device: 1, ..Default::default() };
        write_msg(&mut input, PIPE_OPEN, &open).unwrap();
        write_control(&mut input, Control::Keyframe).unwrap();
        // The input stays open (as the agent's pipe does during a view); the
        // camera stops after a few pictures.
        let (open_tx, open_rx) = std_mpsc::channel::<()>();
        let cameras = Fake { frames: Some(4), ..fake(2) };
        let mut output = Vec::new();
        helper_loop(cameras, Held(std::io::Cursor::new(input), open_rx), &mut output);
        drop(open_tx);
        let mut reader = std::io::Cursor::new(output);
        let mut outs = Vec::new();
        while let Some(out) = read_out(&mut reader).unwrap() {
            outs.push(out);
        }
        let Some(Out::Answer(answer)) = outs.first() else { panic!("no answer first: {outs:?}") };
        assert!(answer.ok);
        assert_eq!((answer.device, answer.width), (1, 80));
        assert!(matches!(outs.get(1), Some(Out::Frame(f)) if f.keyframe), "a keyframe first");
        // Wrong kinds and lengths are refused.
        let mut bad = Vec::new();
        write_msg(&mut bad, 9, &open).unwrap();
        assert!(read_out(&mut std::io::Cursor::new(bad)).is_err());
        let huge = [PIPE_FRAME, 0xff, 0xff, 0xff, 0xff];
        assert!(read_msg(&mut std::io::Cursor::new(huge)).is_err());
        assert!(read_msg(&mut std::io::Cursor::new(Vec::new())).unwrap().is_none());
    }

    // --- The stream. ---

    #[derive(Clone, Default)]
    struct Sent(Arc<Mutex<Vec<Out>>>);

    impl Sent {
        fn all(&self) -> Vec<Out> {
            self.0.lock().unwrap().clone()
        }

        fn answers(&self) -> Vec<CameraAnswer> {
            self.all()
                .into_iter()
                .filter_map(|o| match o {
                    Out::Answer(a) => Some(a),
                    Out::Frame(_) => None,
                })
                .collect()
        }

        fn frames(&self) -> usize {
            self.all().iter().filter(|o| matches!(o, Out::Frame(_))).count()
        }

        async fn wait(&self, what: impl Fn(&Sent) -> bool) {
            for _ in 0..1000 {
                if what(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("not sent: {:?}", self.answers());
        }
    }

    impl Writer for Sent {
        async fn answer(&mut self, answer: &CameraAnswer) -> Result<()> {
            self.0.lock().unwrap().push(Out::Answer(answer.clone()));
            Ok(())
        }

        async fn frame(&mut self, frame: &VideoFrame) -> Result<()> {
            self.0.lock().unwrap().push(Out::Frame(frame.clone()));
            Ok(())
        }
    }

    /// The viewer's side: controls to send; dropping the sender closes the stream.
    struct Viewer(mpsc::UnboundedReceiver<CameraControl>);

    impl Reader for Viewer {
        async fn control(&mut self) -> Result<Option<CameraControl>> {
            Ok(self.0.recv().await)
        }
    }

    struct Setup {
        ctx: Ctx,
        events: mpsc::UnboundedReceiver<AgentEvent>,
        pending: Pending,
        usage: Arc<Usage>,
        cameras: Fake,
    }

    fn setup(cameras: Fake, timeout: Duration) -> Setup {
        let (events_tx, events) = mpsc::unbounded_channel();
        let pending = Pending::default();
        let usage = Arc::new(Usage::default());
        let consent = Consent {
            events: events_tx.clone(),
            pending: pending.clone(),
            session_id: "s1".into(),
            viewer_id: "123456789".into(),
            viewer_name: "Tech".into(),
            timeout,
        };
        let source = {
            let cameras = cameras.clone();
            Arc::new(Local(move || cameras.clone()))
        };
        let ctx = Ctx {
            consent: Some(consent),
            busy: Arc::default(),
            events: Some(events_tx),
            usage: Some(usage.clone()),
            source,
        };
        Setup { ctx, events, pending, usage, cameras }
    }

    /// Starts a view; returns what is sent, the viewer's controls and the task.
    fn view(
        ctx: Ctx,
        refused: impl Fn() -> Option<&'static str> + Send + Sync + 'static,
        stop: impl Future<Output = ()> + Send + 'static,
    ) -> (Sent, mpsc::UnboundedSender<CameraControl>, tokio::task::JoinHandle<Result<()>>) {
        let sent = Sent::default();
        let (viewer_tx, viewer_rx) = mpsc::unbounded_channel();
        let refused = Arc::new(refused);
        let task = tokio::spawn(serve(
            (sent.clone(), Viewer(viewer_rx)),
            CameraOpen::default(),
            ctx,
            move || {
                let refused = refused.clone();
                async move { refused() }
            },
            stop,
            Duration::from_millis(50),
        ));
        (sent, viewer_tx, task)
    }

    /// The question shown to the app, answered with `reply`.
    async fn answer_question(setup: &mut Setup, reply: Option<Reply>) -> String {
        let event = setup.events.recv().await.expect("no question");
        let AgentEvent::CameraRequest { request_id, session_id, viewer_id, viewer_name } = event else {
            panic!("not a question: {event:?}")
        };
        assert_eq!(
            (session_id.as_str(), viewer_id.as_str(), viewer_name.as_str()),
            ("s1", "123456789", "Tech")
        );
        if let Some(reply) = reply {
            assert!(respond(&setup.pending, &request_id, reply));
        }
        request_id
    }

    async fn closed_question(setup: &mut Setup, id: &str) {
        match setup.events.recv().await {
            Some(AgentEvent::CameraRequestClosed { request_id }) => assert_eq!(request_id, id),
            other => panic!("question not withdrawn: {other:?}"),
        }
    }

    async fn ended(task: tokio::task::JoinHandle<Result<()>>) {
        let result = tokio::time::timeout(Duration::from_secs(10), task).await;
        assert!(matches!(result, Ok(Ok(Ok(())))), "the view did not end cleanly: {result:?}");
    }

    /// Each refusal before the question: its key, nothing asked, nothing opened.
    #[tokio::test]
    async fn refused_without_asking() {
        for key in [UNAVAILABLE, RULES, DISABLED, SWITCHED_OFF] {
            let mut setup = setup(fake(1), Duration::from_secs(5));
            let (sent, _viewer, task) = view(setup.ctx.clone(), move || Some(key), std::future::pending());
            ended(task).await;
            assert_eq!(sent.answers().len(), 1);
            assert_eq!((sent.answers()[0].ok, sent.answers()[0].error.as_str()), (false, key));
            assert!(setup.events.try_recv().is_err(), "the person was asked");
            assert!(setup.cameras.opened.lock().unwrap().is_empty());
        }
        // Nobody to ask.
        let setup = setup(fake(1), Duration::from_secs(5));
        let ctx = Ctx { consent: None, ..setup.ctx.clone() };
        let (sent, _viewer, task) = view(ctx, || None, std::future::pending());
        ended(task).await;
        assert_eq!(sent.answers()[0].error, NO_APP);
    }

    /// The person allows it: the answer, frames, the app told, the report flag;
    /// the viewer closes: the camera off, the app told.
    #[tokio::test]
    async fn allowed_then_closed_by_the_viewer() {
        let mut setup = setup(fake(1), Duration::from_secs(5));
        let (sent, viewer, task) = view(setup.ctx.clone(), || None, std::future::pending());
        let id = answer_question(&mut setup, Some(Reply::Allow)).await;
        closed_question(&mut setup, &id).await;
        sent.wait(|s| s.frames() >= 3).await;
        let all = sent.all();
        assert!(matches!(&all[0], Out::Answer(a) if a.ok && a.devices == ["Camera 0"]));
        assert!(matches!(&all[1], Out::Frame(f) if f.keyframe));
        assert!(
            matches!(setup.events.recv().await, Some(AgentEvent::Camera { on: true, viewer_name }) if viewer_name == "Tech")
        );
        assert!(setup.usage.now().camera);
        assert!(setup.ctx.busy.load(Ordering::Relaxed));
        drop(viewer);
        ended(task).await;
        assert!(matches!(setup.events.recv().await, Some(AgentEvent::Camera { on: false, .. })));
        assert!(!setup.ctx.busy.load(Ordering::Relaxed), "a new view can start");
        for _ in 0..500 {
            if setup.cameras.open_now.load(Ordering::Relaxed) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(setup.cameras.open_now.load(Ordering::Relaxed), 0, "the camera stayed open");
    }

    /// Not allowed, no answer, the app closed: the reason, nothing opened, nothing reported.
    #[tokio::test]
    async fn refused_by_the_person() {
        for (reply, key) in
            [(Some(Reply::Refuse), NOT_ACCEPTED), (Some(Reply::NoApp), NO_APP), (None, NO_ANSWER)]
        {
            let mut setup = setup(fake(1), Duration::from_millis(300));
            let (sent, _viewer, task) = view(setup.ctx.clone(), || None, std::future::pending());
            let id = answer_question(&mut setup, reply).await;
            closed_question(&mut setup, &id).await;
            ended(task).await;
            assert_eq!(sent.answers().len(), 1);
            assert_eq!(sent.answers()[0].error, key);
            assert_eq!(sent.frames(), 0);
            assert!(setup.cameras.opened.lock().unwrap().is_empty());
            assert!(!setup.usage.now().camera);
            assert!(setup.pending.lock().unwrap().is_empty());
            // Asked every time: nothing remembered.
            assert!(!setup.ctx.busy.load(Ordering::Relaxed));
        }
    }

    /// The question is withdrawn when the viewer gives up.
    #[tokio::test]
    async fn viewer_gives_up_while_asking() {
        let mut setup = setup(fake(1), Duration::from_secs(30));
        let (sent, viewer, task) = view(setup.ctx.clone(), || None, std::future::pending());
        let id = answer_question(&mut setup, None).await;
        drop(viewer);
        closed_question(&mut setup, &id).await;
        ended(task).await;
        assert!(sent.all().is_empty());
        assert!(setup.pending.lock().unwrap().is_empty());
    }

    /// Switched off during the view: the reason, then the stream ends and the camera is closed.
    #[tokio::test]
    async fn switch_off_closes() {
        let mut setup = setup(fake(1), Duration::from_secs(5));
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let stop = async move {
            let _ = stop_rx.await;
        };
        let (sent, _viewer, task) = view(setup.ctx.clone(), || None, stop);
        answer_question(&mut setup, Some(Reply::Allow)).await;
        sent.wait(|s| s.frames() >= 2).await;
        stop_tx.send(()).unwrap();
        ended(task).await;
        let answers = sent.answers();
        assert_eq!(answers.last().map(|a| a.error.as_str()), Some(SWITCHED_OFF));
    }

    /// Switched off while the person is asked: the question withdrawn, the reason.
    #[tokio::test]
    async fn switch_off_while_asking() {
        let mut setup = setup(fake(1), Duration::from_secs(30));
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let stop = async move {
            let _ = stop_rx.await;
        };
        let (sent, _viewer, task) = view(setup.ctx.clone(), || None, stop);
        let id = answer_question(&mut setup, None).await;
        stop_tx.send(()).unwrap();
        closed_question(&mut setup, &id).await;
        ended(task).await;
        assert_eq!(sent.answers()[0].error, SWITCHED_OFF);
    }

    /// The rules (or the setting) change during the view: closed with the reason.
    #[tokio::test]
    async fn no_longer_allowed_closes() {
        let mut setup = setup(fake(1), Duration::from_secs(5));
        let rules = Arc::new(AtomicBool::new(false));
        let now = rules.clone();
        let refused = move || now.load(Ordering::Relaxed).then_some(RULES);
        let (sent, _viewer, task) = view(setup.ctx.clone(), refused, std::future::pending());
        answer_question(&mut setup, Some(Reply::Allow)).await;
        sent.wait(|s| s.frames() >= 2).await;
        rules.store(true, Ordering::Relaxed);
        ended(task).await;
        assert_eq!(sent.answers().last().map(|a| a.error.as_str()), Some(RULES));
    }

    /// One view at a time: a second one while the first is open is busy, without asking.
    #[tokio::test]
    async fn one_view_at_a_time() {
        let mut setup = setup(fake(1), Duration::from_secs(5));
        let (sent, viewer, task) = view(setup.ctx.clone(), || None, std::future::pending());
        answer_question(&mut setup, Some(Reply::Allow)).await;
        sent.wait(|s| s.frames() >= 1).await;
        let (second, _viewer2, task2) = view(setup.ctx.clone(), || None, std::future::pending());
        ended(task2).await;
        assert_eq!(second.answers()[0].error, BUSY);
        drop(viewer);
        ended(task).await;
        // Then a new one is asked again.
        let (_third, _viewer3, _task3) = view(setup.ctx.clone(), || None, std::future::pending());
        loop {
            match setup.events.recv().await.expect("events") {
                AgentEvent::CameraRequest { .. } => break,
                _ => continue,
            }
        }
    }

    /// Another camera through the stream: a new answer and frames, no new question.
    #[tokio::test]
    async fn device_switch_on_the_stream() {
        let mut setup = setup(fake(2), Duration::from_secs(5));
        let (sent, viewer, task) = view(setup.ctx.clone(), || None, std::future::pending());
        let id = answer_question(&mut setup, Some(Reply::Allow)).await;
        closed_question(&mut setup, &id).await;
        sent.wait(|s| s.frames() >= 1).await;
        viewer.send(CameraControl { kind: Some(camera_control::Kind::Device(1)) }).unwrap();
        sent.wait(|s| s.answers().len() >= 2).await;
        let answer = &sent.answers()[1];
        assert!(answer.ok);
        assert_eq!(answer.device, 1);
        let before = sent.frames();
        sent.wait(|s| s.frames() > before).await;
        // No other question, the camera told on only once.
        assert!(matches!(setup.events.recv().await, Some(AgentEvent::Camera { on: true, .. })));
        assert!(setup.events.try_recv().is_err());
        drop(viewer);
        ended(task).await;
    }
}
