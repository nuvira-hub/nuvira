//! "Continue as administrator" (docs/58-continue-as-administrator.md): on Windows
//! the app's own agent, a normal process of the person's, hands the session in
//! progress over to an agent that runs as SYSTEM for that session only, started
//! after the person accepted here and in the Windows prompt.
//!
//! This part is the same on every system and knows nothing of Windows: the
//! question to the person, the messages between the two agents ([`ToElevated`],
//! [`FromElevated`], one JSON line each), the app's side while the other agent
//! serves ([`serve`]) and the other agent's life ([`serve_handed_over`]). How it is
//! started and how the channel is made sure of is a [`Starter`] (`elevate_win`).

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use nuvira_codec::EncoderPlan;
use nuvira_proto::v1::{ElevateState, elevate_state::Phase};
use nuvira_transport::identity::Identity;
use nuvira_transport::signal::{TransportMode, known_server};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf,
};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tracing::{info, warn};

use crate::resume::Resumes;
use crate::switches::Switches;
use crate::{AgentCommand, AgentConfig, AgentEvent, Kept, Permissions, Served, ServerOptions, serve_once};

/// This session cannot (no keyboard and mouse, a guest, an agent that has it all).
pub(crate) const UNAVAILABLE: &str = "@agent.elevate_unavailable";
/// Not while the person cannot see the question.
const PRIVACY: &str = "@agent.elevate_privacy";
/// Forbidden by the server's rules or by the limits of the session.
const RULES: &str = "@agent.elevate_rules";
const NOT_ACCEPTED: &str = "@agent.elevate_not_accepted";
const NO_ANSWER: &str = "@agent.elevate_no_answer";
/// The Windows prompt was refused, or closed by itself.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const PROMPT_REFUSED: &str = "@agent.elevate_prompt_refused";
/// A prompt of an earlier request is still open.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const PROMPT_OPEN: &str = "@agent.elevate_prompt_open";
/// NuviraHub's service is installed on this computer.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const INSTALLED: &str = "@agent.elevate_installed";
/// Followed by ": <English detail>".
pub(crate) const FAILED: &str = "@agent.elevate_failed";

/// How long the agent that runs as administrator has to register on the server.
const ONLINE_WAIT: Duration = Duration::from_secs(40);
/// How long it has to take the session over.
const TAKE_WAIT: Duration = Duration::from_secs(5);
/// How long it waits for that session before it ends.
const START_LIMIT: Duration = Duration::from_secs(60);
/// How long it stays after the end, for the session's report to the server.
const END_GRACE: Duration = Duration::from_secs(2);
/// Asked to end without a session that it knows of: one accepted at that very
/// moment (its event not seen yet) has this long to be closed with its reason.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

pub(crate) fn failed(error: &str) -> ElevateState {
    ElevateState { phase: Phase::Failed as i32, error: error.to_string() }
}

fn phase(phase: Phase) -> ElevateState {
    ElevateState { phase: phase as i32, error: String::new() }
}

/// Why a request is refused before the person is asked, if it is: a session
/// without keyboard and mouse now (it would gain nothing it may use), the rules (they
/// may have changed since the session started), or the person's screen covered.
pub(crate) fn refusal(input_on: bool, forbidden: bool, privacy_on: bool) -> Option<&'static str> {
    if !input_on {
        Some(UNAVAILABLE)
    } else if forbidden {
        Some(RULES)
    } else if privacy_on {
        Some(PRIVACY)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// The channel between the two agents.

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// The channel to the other agent, once each side knows who the other is.
pub struct Link {
    lines: Lines<BufReader<ReadHalf<Box<dyn Stream>>>>,
    write: WriteHalf<Box<dyn Stream>>,
}

impl Link {
    pub fn new(stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Self {
        let (read, write) = tokio::io::split(Box::new(stream) as Box<dyn Stream>);
        Self { lines: BufReader::new(read).lines(), write }
    }

    pub(crate) async fn send(&mut self, message: &impl Serialize) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        self.write.write_all(&line).await?;
        self.write.flush().await?;
        Ok(())
    }

    /// `None` when the other side closed it. Can be dropped halfway without losing
    /// anything.
    pub(crate) async fn recv<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        match self.lines.next_line().await? {
            // The line is not in the error: it can hold a key.
            Some(line) => Ok(Some(serde_json::from_str(&line).ok().context("message not understood")?)),
            None => Ok(None),
        }
    }
}

/// From the app's agent to the one that runs as administrator. Never logged.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ToElevated {
    /// First: proves that this is the app the person accepted in.
    #[cfg_attr(not(windows), allow(dead_code))]
    Secret {
        secret: String,
    },
    HandOff {
        hand_off: Box<HandOff>,
    },
    /// The session to go on with (`Resumes::record`).
    Resume {
        record: String,
    },
    Command {
        command: AgentCommand,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum FromElevated {
    /// Registered on the server in the place of the app's agent.
    Online,
    /// The answer to [`ToElevated::Resume`].
    Resumed {
        ok: bool,
    },
    Event {
        event: AgentEvent,
    },
    Failed {
        error: String,
    },
}

/// What the other agent needs to be this same computer.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct HandOff {
    server_name: String,
    /// Fingerprint, as `nuvira_transport::fingerprint_hex`.
    server_key: Option<String>,
    transport: String,
    server_ws: Option<String>,
    /// The device key (hexadecimal): kept in memory there.
    device_key: String,
    password: String,
    confirm: bool,
    language: String,
    permissions: Permissions,
    display: Option<usize>,
    synthetic: Option<(u32, u32, u32)>,
    bitrate_kbps: u32,
    fps: u32,
    fixed_bitrate: bool,
    plan: String,
}

fn transport_name(mode: TransportMode) -> &'static str {
    match mode {
        TransportMode::Auto => "auto",
        TransportMode::Udp => "udp",
        TransportMode::WebSocket => "websocket",
    }
}

fn transport_of(name: &str) -> TransportMode {
    match name {
        "udp" => TransportMode::Udp,
        "websocket" => TransportMode::WebSocket,
        _ => TransportMode::Auto,
    }
}

fn plan_name(plan: EncoderPlan) -> &'static str {
    match plan {
        EncoderPlan::Software => "software",
        EncoderPlan::Hardware => "hardware",
        EncoderPlan::HardwareGpu => "hardware_gpu",
    }
}

fn plan_of(name: &str) -> EncoderPlan {
    match name {
        "hardware" => EncoderPlan::Hardware,
        "hardware_gpu" => EncoderPlan::HardwareGpu,
        _ => EncoderPlan::Software,
    }
}

// ---------------------------------------------------------------------------
// The app's agent: the question and the handover.

/// The other agent starting: its channel, once both sides checked each other.
pub type Connect = Pin<Box<dyn Future<Output = Result<Link, String>> + Send>>;
/// The Windows prompt: ends when the person answered it.
pub type Prompt = Pin<Box<dyn Future<Output = Result<Connect, String>> + Send>>;
/// Asks Windows (the UAC prompt) and starts the other agent. Errors are "@key" or
/// "@key: detail".
pub type Starter = Arc<dyn Fn() -> Prompt + Send + Sync>;

/// How the person's program is started as administrator here; `None` where there is
/// nothing to gain or no way to do it.
pub(crate) fn system_starter() -> Option<Starter> {
    #[cfg(windows)]
    return crate::elevate_win::starter();
    #[cfg(not(windows))]
    None
}

/// Of an agent that can hand its session over.
pub(crate) struct Elevation {
    starter: Starter,
    config: AgentConfig,
    opts: ServerOptions,
    identity: Arc<Identity>,
    password: Arc<Mutex<String>>,
    /// The question shown: its ID and who waits for the answer.
    pending: Mutex<Option<(String, oneshot::Sender<bool>)>>,
    /// The other agent takes (or has) this one's place on the server.
    replaced: watch::Sender<bool>,
    link: Mutex<Option<Link>>,
    ready: Notify,
}

impl Elevation {
    pub(crate) fn new(
        starter: Starter,
        config: &AgentConfig,
        opts: &ServerOptions,
        identity: Arc<Identity>,
        password: Arc<Mutex<String>>,
    ) -> Self {
        Self {
            starter,
            config: config.clone(),
            opts: opts.clone(),
            identity,
            password,
            pending: Mutex::new(None),
            replaced: watch::channel(false).0,
            link: Mutex::new(None),
            ready: Notify::new(),
        }
    }

    /// The person's answer; `false` when that question is no longer waiting.
    pub(crate) fn respond(&self, request_id: &str, accept: bool) -> bool {
        let mut pending = self.pending.lock().expect("elevation");
        match pending.take_if(|(id, _)| id == request_id) {
            Some((_, tx)) => tx.send(accept).is_ok(),
            None => false,
        }
    }

    pub(crate) fn replaced(&self) -> bool {
        *self.replaced.borrow()
    }

    pub(crate) async fn not_replaced(&self) {
        let _ = self.replaced.subscribe().wait_for(|replaced| !replaced).await;
    }

    /// The other agent is ready for the session: the channel to it.
    pub(crate) async fn handed_over(&self) -> Link {
        loop {
            self.ready.notified().await;
            if let Some(link) = self.link.lock().expect("elevation").take() {
                return link;
            }
        }
    }

    fn hand_off(&self, permissions: Permissions) -> HandOff {
        let key = self.opts.server_key.or_else(|| known_server::get(&self.opts.server_name));
        HandOff {
            server_name: self.opts.server_name.clone(),
            server_key: key.map(|k| nuvira_transport::fingerprint_hex(&k)),
            transport: transport_name(self.opts.transport).into(),
            server_ws: self.opts.server_ws.clone(),
            device_key: nuvira_secret::hex(&self.identity.export_der()),
            password: self.password.lock().expect("password").clone(),
            confirm: self.opts.confirm,
            language: nuvira_i18n::lang().into(),
            // Nothing on the local network: that would need a firewall rule.
            permissions: Permissions { lan: false, ..permissions },
            display: self.config.display,
            synthetic: self.config.synthetic,
            bitrate_kbps: self.config.bitrate_kbps,
            fps: self.config.fps,
            fixed_bitrate: self.config.fixed_bitrate,
            plan: plan_name(self.config.plan).into(),
        }
    }
}

/// The technician who asks.
pub(crate) struct Asker {
    pub(crate) session_id: String,
    pub(crate) viewer_id: String,
    pub(crate) viewer_name: String,
}

/// A request in progress ([`run`]); dropped with its session.
pub(crate) type Running = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The remote keyboard and mouse held back: the technician must not answer the
/// question, nor a prompt that is not on the secure desktop.
struct Held(Arc<Switches>);

impl Held {
    fn new(switches: Arc<Switches>) -> Self {
        switches.hold_input(true);
        Self(switches)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.hold_input(false);
    }
}

/// The question shown, withdrawn however the wait ends.
struct Asked<'a> {
    elevation: &'a Elevation,
    events: &'a mpsc::UnboundedSender<AgentEvent>,
    request_id: String,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        *self.elevation.pending.lock().expect("elevation") = None;
        let request_id = std::mem::take(&mut self.request_id);
        let _ = self.events.send(AgentEvent::ElevateRequestClosed { request_id });
    }
}

/// The agent here is replaced on the server; again the one there if the handover
/// does not come to its end.
struct Replaced<'a> {
    elevation: &'a Elevation,
    done: bool,
}

impl Drop for Replaced<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.elevation.replaced.send_replace(false);
        }
    }
}

async fn ask(
    elevation: &Elevation,
    who: &Asker,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> Result<(), &'static str> {
    let request_id = format!("{}.elevate.{}", who.session_id, nuvira_secret::random_password());
    let (tx, rx) = oneshot::channel();
    *elevation.pending.lock().expect("elevation") = Some((request_id.clone(), tx));
    let _asked = Asked { elevation, events, request_id: request_id.clone() };
    let _ = events.send(AgentEvent::ElevateRequest {
        request_id,
        viewer_id: who.viewer_id.clone(),
        viewer_name: who.viewer_name.clone(),
    });
    match tokio::time::timeout(crate::CONFIRM_TIMEOUT, rx).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(NOT_ACCEPTED),
        _ => Err(NO_ANSWER),
    }
}

/// The technician asked to continue as administrator: the question to the person,
/// the Windows prompt, the other agent started, registered and given the session.
/// Then this agent leaves (`serve_once`), which ends this future. Any refusal or
/// error leaves the session as it was, and says so on both sides.
pub(crate) async fn run(
    elevation: Arc<Elevation>,
    who: Asker,
    permissions: Permissions,
    resume: Arc<Resumes>,
    events: mpsc::UnboundedSender<AgentEvent>,
    switches: Arc<Switches>,
    states: mpsc::UnboundedSender<ElevateState>,
) {
    match hand_over(&elevation, &who, permissions, &resume, &events, switches, &states).await {
        // The session is about to be closed for the other agent.
        Ok(()) => std::future::pending().await,
        Err(error) => {
            info!(error, "not continued as administrator: the session goes on as it was");
            if error != NOT_ACCEPTED {
                let _ = events.send(AgentEvent::Elevated { on: false, error: error.clone() });
            }
            let _ = states.send(failed(&error));
        }
    }
}

async fn hand_over(
    elevation: &Elevation,
    who: &Asker,
    permissions: Permissions,
    resume: &Resumes,
    events: &mpsc::UnboundedSender<AgentEvent>,
    switches: Arc<Switches>,
    states: &mpsc::UnboundedSender<ElevateState>,
) -> Result<(), String> {
    let held = Held::new(switches);
    info!(viewer = who.viewer_name, "continue as administrator: asking the person at the PC");
    let _ = states.send(phase(Phase::Asked));
    ask(elevation, who, events).await?;
    info!("continue as administrator: accepted by the person at the PC, Windows asks now");
    let _ = states.send(phase(Phase::Prompt));
    let connect = (elevation.starter)().await?;
    drop(held);
    let _ = states.send(phase(Phase::Starting));
    let mut link = connect.await?;
    info!("the agent that runs as administrator started");
    let detail = |e: anyhow::Error| format!("{FAILED}: {e:#}");
    let late = |what: &str| format!("{FAILED}: {what}");

    // From here the other agent may take the ID on the server.
    let mut replaced = Replaced { elevation, done: false };
    elevation.replaced.send_replace(true);
    let hand_off = Box::new(elevation.hand_off(permissions));
    link.send(&ToElevated::HandOff { hand_off }).await.map_err(detail)?;
    tokio::time::timeout(ONLINE_WAIT, answer(&mut link, |m| matches!(m, FromElevated::Online).then_some(())))
        .await
        .map_err(|_| late("it did not reach the server in time"))?
        .map_err(detail)?;
    let record = resume
        .record(true, Instant::now(), SystemTime::now())
        .ok_or_else(|| late("the session cannot be reopened"))?;
    link.send(&ToElevated::Resume { record }).await.map_err(detail)?;
    let resumed = |m: &FromElevated| match m {
        FromElevated::Resumed { ok } => Some(*ok),
        _ => None,
    };
    let taken = tokio::time::timeout(TAKE_WAIT, answer(&mut link, resumed))
        .await
        .map_err(|_| late("it did not take the session in time"))?
        .map_err(detail)?;
    if !taken {
        return Err(late("it could not take the session"));
    }
    replaced.done = true;
    *elevation.link.lock().expect("elevation") = Some(link);
    elevation.ready.notify_one();
    Ok(())
}

/// The first message of the other agent that `wanted` takes; the rest is only for
/// the app once it serves.
async fn answer<T>(link: &mut Link, wanted: impl Fn(&FromElevated) -> Option<T>) -> Result<T> {
    loop {
        match link.recv::<FromElevated>().await? {
            Some(FromElevated::Failed { error }) => bail!("{error}"),
            Some(message) => {
                if let Some(found) = wanted(&message) {
                    return Ok(found);
                }
            }
            None => bail!("it ended before taking the session"),
        }
    }
}

// ---------------------------------------------------------------------------
// The app's side while the other agent serves.

/// Whether a command of the person's goes to the other agent, and whether this one
/// applies it when it is back (the settings are kept here: nothing there stays).
fn route(command: &AgentCommand) -> (bool, bool) {
    match command {
        AgentCommand::Respond { .. }
        | AgentCommand::RespondCamera { .. }
        | AgentCommand::RespondElevate { .. }
        | AgentCommand::EndSession
        | AgentCommand::NewPassword
        | AgentCommand::Chat { .. }
        | AgentCommand::MuteMicrophone { .. }
        | AgentCommand::Switch { .. } => (true, false),
        AgentCommand::AllowPrivacy { .. }
        | AgentCommand::AllowTerminal { .. }
        | AgentCommand::AllowTunnel { .. }
        | AgentCommand::AllowSystemTools { .. }
        | AgentCommand::AllowCamera { .. }
        | AgentCommand::AllowPrint { .. }
        | AgentCommand::AllowRecording { .. }
        | AgentCommand::IdleMinutes { .. }
        | AgentCommand::LockOnEnd { .. } => (true, true),
        AgentCommand::RequestSupport { .. }
        | AgentCommand::CancelSupport
        | AgentCommand::LanVisible { .. }
        | AgentCommand::GetAccess
        | AgentCommand::SetAlias { .. }
        | AgentCommand::ErrorReportsChoice { .. }
        | AgentCommand::SendErrorReports { .. } => (false, true),
    }
}

/// Whether an event of the other agent is for the app: not what it would say from
/// its empty data folder.
fn for_the_app(event: &AgentEvent) -> bool {
    !matches!(
        event,
        AgentEvent::Connecting
            | AgentEvent::Access { .. }
            | AgentEvent::Alias { .. }
            | AgentEvent::Support { .. }
            | AgentEvent::ErrorReportsChoice { .. }
            | AgentEvent::ErrorReportStored { .. }
    )
}

/// The agent here, then the one that runs as administrator, then the one here
/// again, as `crate::serve_via_server` says.
#[doc(hidden)]
pub async fn serve(
    config: AgentConfig,
    opts: ServerOptions,
    password: Arc<Mutex<String>>,
    events: mpsc::UnboundedSender<AgentEvent>,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    starter: Option<Starter>,
) -> Result<()> {
    let starter = starter.filter(|_| opts.app && !opts.unattended && !config.view_only);
    let resume = Arc::new(Resumes::default());
    let reports = Arc::default();
    let mut later = Vec::new();
    loop {
        #[cfg(target_os = "macos")]
        crate::behind::back(&config).await;
        let kept = Kept {
            resume: resume.clone(),
            reports: Arc::clone(&reports),
            commands: std::mem::take(&mut later),
            starter: starter.clone(),
            ..Default::default()
        };
        let served =
            serve_once(config.clone(), opts.clone(), password.clone(), events.clone(), &mut commands, kept);
        match Box::pin(served).await? {
            Served::Over => return Ok(()),
            #[cfg(target_os = "macos")]
            Served::Behind => {}
            Served::HandedOver(link) => {
                info!("the session goes on as administrator");
                if !pass_on(link, &password, &events, &mut commands, &resume, &mut later).await {
                    return Ok(());
                }
                info!("the agent that ran as administrator ended: this one is back");
            }
        }
    }
}

/// Passes events and commands on until the other agent ends (`true`), or the app
/// closes its side (`false`): dropping the channel ends the other agent.
async fn pass_on(
    mut link: Link,
    password: &Mutex<String>,
    events: &mpsc::UnboundedSender<AgentEvent>,
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    resume: &Resumes,
    later: &mut Vec<AgentCommand>,
) -> bool {
    let mut in_session = false;
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { return false };
                let (now, after) = route(&command);
                if after {
                    later.push(command.clone());
                }
                if now && link.send(&ToElevated::Command { command }).await.is_err() {
                    break;
                }
            }
            message = link.recv::<FromElevated>() => {
                let event = match message {
                    Ok(Some(FromElevated::Event { event })) => event,
                    Ok(Some(FromElevated::Failed { error })) => {
                        warn!("the agent that runs as administrator: {error}");
                        continue;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => break,
                    Err(e) => {
                        warn!("channel with the agent that runs as administrator: {e:#}");
                        break;
                    }
                };
                let mut started = false;
                match &event {
                    AgentEvent::SessionStarted { .. } => {
                        (in_session, started) = (true, true);
                        // The session is there now: never reopened here too.
                        resume.forget();
                    }
                    AgentEvent::SessionEnded { .. } => in_session = false,
                    AgentEvent::Password { password: new } => {
                        *password.lock().expect("password") = new.clone();
                    }
                    _ => {}
                }
                if for_the_app(&event) {
                    let _ = events.send(event);
                }
                if started {
                    let _ = events.send(AgentEvent::Elevated { on: true, error: String::new() });
                }
            }
        }
    }
    if in_session {
        let _ = events.send(AgentEvent::SessionEnded { error: None });
    }
    true
}

// ---------------------------------------------------------------------------
// The agent that runs as administrator.

/// When it ends: it lives for one session.
struct Life {
    in_session: bool,
    /// Without a session since then.
    since: Instant,
    /// The session was not handed over yet.
    expecting: bool,
}

impl Life {
    fn new(now: Instant) -> Self {
        Self { in_session: false, since: now, expecting: true }
    }

    fn handed_over(&mut self, now: Instant) {
        (self.expecting, self.since) = (false, now);
    }

    fn event(&mut self, event: &AgentEvent, now: Instant) {
        match event {
            AgentEvent::SessionStarted { .. } => (self.in_session, self.expecting) = (true, false),
            AgentEvent::SessionEnded { .. } => (self.in_session, self.since) = (false, now),
            _ => {}
        }
    }

    /// `waits`: a session lost (or handed over) can still be reopened.
    fn over(&self, waits: bool, now: Instant) -> bool {
        let limit = if self.expecting { START_LIMIT } else { END_GRACE };
        !self.in_session && !waits && now.saturating_duration_since(self.since) >= limit
    }
}

/// The agent that runs as administrator, on the channel to the app's agent: takes
/// its place on the server and the one session handed over, and ends with it, or
/// when the channel closes. `data_dir`: a folder of its own, removed afterwards.
#[doc(hidden)]
pub async fn serve_handed_over(mut link: Link, data_dir: PathBuf) -> Result<()> {
    let first = tokio::time::timeout(TAKE_WAIT, link.recv::<ToElevated>()).await;
    let Some(ToElevated::HandOff { hand_off: h }) = first.context("nothing from the app")?? else {
        bail!("the app did not say what to serve");
    };
    nuvira_i18n::init(Some(&h.language));
    let der = nuvira_secret::unhex(&h.device_key).context("device key")?;
    let config = AgentConfig {
        display: h.display,
        synthetic: h.synthetic,
        bitrate_kbps: h.bitrate_kbps,
        fps: h.fps,
        plan: plan_of(&h.plan),
        fixed_bitrate: h.fixed_bitrate,
        view_only: false,
    };
    let opts = ServerOptions {
        server_name: h.server_name.clone(),
        server_key: h.server_key.as_deref().map(nuvira_transport::parse_fingerprint).transpose()?,
        transport: transport_of(&h.transport),
        server_ws: h.server_ws.clone(),
        // Never read nor written: only its folder counts.
        identity_path: data_dir.join("device.key"),
        confirm: h.confirm,
        permanent_password_hash: None,
        info_file: None,
        unattended: false,
        app: true,
    };
    let resume = Arc::new(Resumes::default());
    let kept = Kept {
        identity: Some(Arc::new(Identity::from_der(&der)?)),
        permissions: Some(h.permissions),
        resume: resume.clone(),
        only_resumed: true,
        ..Default::default()
    };
    let password = Arc::new(Mutex::new(h.password.clone()));
    drop((h, der));
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let (commands, mut commands_rx) = mpsc::unbounded_channel();
    let mut serve = Box::pin(serve_once(config, opts, password, events_tx, &mut commands_rx, kept));
    let mut life = Life::new(Instant::now());
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    // Set once the app is gone: the session is being closed.
    let mut closing: Option<Instant> = None;
    // Set once the person ended it while no session was seen here.
    let mut ending: Option<Instant> = None;
    loop {
        tokio::select! {
            served = &mut serve => {
                if let Err(e) = &served {
                    let _ = link.send(&FromElevated::Failed { error: format!("{e:#}") }).await;
                }
                return served.map(|_| ());
            }
            Some(event) = events.recv() => {
                life.event(&event, Instant::now());
                if closing.is_some() {
                    continue;
                }
                if matches!(event, AgentEvent::Online { .. }) {
                    let _ = link.send(&FromElevated::Online).await;
                }
                let _ = link.send(&FromElevated::Event { event }).await;
            }
            message = link.recv::<ToElevated>(), if closing.is_none() => match message {
                Ok(Some(ToElevated::Resume { record })) => {
                    let ok = resume.put(&record, Instant::now(), SystemTime::now());
                    life.handed_over(Instant::now());
                    info!(ok, "session handed over by the app's agent");
                    let _ = link.send(&FromElevated::Resumed { ok }).await;
                }
                Ok(Some(ToElevated::Command { command })) => {
                    if matches!(command, AgentCommand::EndSession) && !life.in_session {
                        // The technician is away: nobody comes back to it. Or just
                        // came back: that session is closed as any other.
                        info!("ended by the person at the PC while the technician was away");
                        resume.forget();
                        ending = Some(Instant::now());
                    }
                    let _ = commands.send(command);
                }
                Ok(Some(_)) => warn!("message out of place from the app: ignored"),
                other => {
                    if let Err(e) = other {
                        warn!("channel with the app: {e:#}");
                    }
                    info!("the app closed the channel: the session ends");
                    resume.forget();
                    let _ = commands.send(AgentCommand::EndSession);
                    closing = Some(Instant::now());
                }
            },
            _ = tick.tick() => {
                let now = Instant::now();
                let gone = closing.or(ending).is_some_and(|at| {
                    at.elapsed() >= if life.in_session { Duration::from_secs(3) } else { CLOSE_GRACE }
                });
                if gone || life.over(resume.waits(now), now) {
                    info!("nothing left to serve as administrator");
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "elevate_tests.rs"]
mod tests;
