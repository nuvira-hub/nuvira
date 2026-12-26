//! Local channel between the service's agent and the app of the person at the PC.
//!
//! With nuvira-service the agent runs as SYSTEM and the app as the user. To show
//! the ID and the temporary password and to confirm requests, the app connects to
//! the named pipe `\\.\pipe\nuvira-agent-<session>` created by the agent:
//! - access allowed to SYSTEM, administrators and the person signed in to the
//!   session ([`pipe_sddl`]); the agent accepts only apps of its own Windows session;
//! - the app accepts only a pipe of its own session made by SYSTEM ([`check_server`]);
//! - one JSON line per message: [`ToApp`] towards the app, [`AgentCommand`] towards the agent;
//! - one app at a time, which receives the current state as soon as it connects;
//! - with no app connected nobody can confirm: requests are rejected.

#[cfg(windows)]
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
#[cfg(windows)]
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
#[cfg(windows)]
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
#[cfg(windows)]
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
#[cfg(windows)]
use windows::Win32::System::Pipes::GetNamedPipeClientSessionId;
#[cfg(windows)]
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
#[cfg(windows)]
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
};
#[cfg(windows)]
use windows::Win32::System::Threading::GetCurrentProcessId;
#[cfg(windows)]
use windows::core::{HSTRING, PCWSTR};

use crate::{AgentCommand, AgentEvent};

/// The service's file naming a version whose installation keeps failing
/// ([`nuvira_update::BLOCKED_FILE`]), set by the service's agent on Windows.
static UPDATE_BLOCKED: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Tells the apps when the service's updates keep failing (see [`UPDATE_BLOCKED`]).
pub fn watch_update_blocked(path: std::path::PathBuf) {
    let _ = UPDATE_BLOCKED.set(path);
}

/// The agent's (on Windows the service's) [`nuvira_update::STALE_FILE`]: updates
/// look held back.
static UPDATE_STALE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Tells the apps when updates look held back (see [`UPDATE_STALE`]).
pub fn watch_update_stale(path: std::path::PathBuf) {
    let _ = UPDATE_STALE.set(path);
}

fn update_stale() -> Option<nuvira_update::Stale> {
    nuvira_update::read_stale(UPDATE_STALE.get()?)
}

/// The version the service cannot install, if any. Not once that version (or a
/// later one) is installed anyway, by hand from the website: the service removes
/// the file only at its next check, minutes or hours later.
fn update_blocked() -> Option<String> {
    let text = std::fs::read_to_string(UPDATE_BLOCKED.get()?).ok()?;
    still_blocked(text.trim())
}

/// `version` named by the blocked file, if it is still newer than this program.
fn still_blocked(version: &str) -> Option<String> {
    nuvira_update::newer(version, nuvira_update::CURRENT).then(|| version.to_string())
}

/// How often the agent looks at that file while an app is connected.
const UPDATE_BLOCKED_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Messages from the agent to the app.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToApp {
    /// First message: server the agent is registered on and version of the program
    /// (an app started before the service updated it is older: it offers a restart).
    Info {
        server: String,
        #[serde(default)]
        version: String,
        /// A version the service keeps failing to install: an antivirus or
        /// anti-ransomware program on the PC stops it. Sent again when it changes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update_blocked: Option<String>,
        /// Updates look held back: the newest version the server offers is old
        /// or has no signed time (since 0.29). Sent again when it changes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update_stale: Option<nuvira_update::Stale>,
    },
    Event {
        event: AgentEvent,
    },
}

/// Windows session of the current process.
#[cfg(windows)]
pub fn current_session() -> u32 {
    let mut session = 0;
    let _ = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
    session
}

#[cfg(windows)]
fn pipe_name(session: u32) -> String {
    match test_pipe() {
        Some(suffix) => format!(r"\\.\pipe\nuvira-agent-{session}-{suffix}"),
        None => format!(r"\\.\pipe\nuvira-agent-{session}"),
    }
}

/// Tests only: `NUVIRA_TEST_PIPE=<name>` gives an agent started by hand with
/// `--ipc` and an app started by hand a channel of their own next to an installed
/// service's (whose name they would otherwise take or find held), and lets the
/// app take that channel from its own program (not the service's, not SYSTEM).
/// An app started so is also not the one app at a time and leaves the
/// nuvirahub:// links to the installed one. Never set by the service or the
/// installer.
#[cfg(windows)]
pub fn test_pipe() -> Option<String> {
    std::env::var("NUVIRA_TEST_PIPE")
        .ok()
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

/// The NuviraHub service is installed (a normal user can check this too).
#[cfg(windows)]
pub fn service_installed() -> bool {
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let service = OpenServiceW(scm, &HSTRING::from("nuvira"), SERVICE_QUERY_STATUS);
        if let Ok(service) = service {
            let _ = CloseServiceHandle(service);
        }
        let _ = CloseServiceHandle(scm);
        service.is_ok()
    }
}

/// State to repeat to every app that connects.
#[derive(Default)]
struct Snapshot {
    status: Option<AgentEvent>,
    password: Option<AgentEvent>,
    session: Option<AgentEvent>,
    incoming: Option<AgentEvent>,
    support: Option<AgentEvent>,
    recording: Option<AgentEvent>,
    permissions: Option<AgentEvent>,
    guests: Option<AgentEvent>,
    rules: Option<AgentEvent>,
    access: Option<AgentEvent>,
    alias: Option<AgentEvent>,
    microphone: Option<AgentEvent>,
    /// The question about the camera shown now (remote camera).
    camera_request: Option<AgentEvent>,
    /// The technician sees the camera.
    camera: Option<AgentEvent>,
    /// The error reports' choice kept in the service's data folder.
    error_choice: Option<AgentEvent>,
}

impl Snapshot {
    fn apply(&mut self, event: &AgentEvent) {
        let slot = match event {
            AgentEvent::Connecting | AgentEvent::Online { .. } | AgentEvent::Offline { .. } => {
                &mut self.status
            }
            AgentEvent::Password { .. } => &mut self.password,
            // Without the notice of a reconnection: an app opened later sees the
            // session, not "the technician reconnected" again.
            AgentEvent::SessionStarted { viewer_id, viewer_name, direct, terminal, no_screen, reconnected: true } => {
                self.session = Some(AgentEvent::SessionStarted {
                    viewer_id: viewer_id.clone(),
                    viewer_name: viewer_name.clone(),
                    direct: *direct,
                    terminal: *terminal,
                    no_screen: *no_screen,
                    reconnected: false,
                });
                return;
            }
            AgentEvent::SessionStarted { .. } => &mut self.session,
            AgentEvent::Incoming { .. } => &mut self.incoming,
            AgentEvent::Support { closed: true, .. } => {
                self.support = None;
                return;
            }
            AgentEvent::Support { .. } => &mut self.support,
            AgentEvent::SessionEnded { .. } => {
                self.session = None;
                self.recording = None;
                self.microphone = None;
                self.camera = None;
                self.camera_request = None;
                self.permissions = None;
                self.guests = None;
                return;
            }
            AgentEvent::IncomingClosed { .. } => {
                self.incoming = None;
                return;
            }
            AgentEvent::CameraRequest { .. } => &mut self.camera_request,
            AgentEvent::CameraRequestClosed { request_id } => {
                if matches!(&self.camera_request, Some(AgentEvent::CameraRequest { request_id: shown, .. }) if shown == request_id)
                {
                    self.camera_request = None;
                }
                return;
            }
            // Chat messages only matter to the app connected at that moment.
            AgentEvent::Chat { .. }
            | AgentEvent::FileReceived { .. }
            | AgentEvent::SystemAction { .. }
            | AgentEvent::CredentialTyped { .. }
            // Never from a service's agent: it is the administrator already.
            | AgentEvent::ElevateRequest { .. }
            | AgentEvent::ElevateRequestClosed { .. }
            | AgentEvent::Elevated { .. }
            | AgentEvent::ErrorReportStored { .. } => return,
            // Repeated with the session (an app opened during it still shows the notice).
            AgentEvent::Recording { .. } => &mut self.recording,
            AgentEvent::Microphone { .. } => &mut self.microphone,
            AgentEvent::Camera { .. } => &mut self.camera,
            AgentEvent::Permissions { .. } => &mut self.permissions,
            AgentEvent::Guests { .. } => &mut self.guests,
            AgentEvent::Rules { .. } => &mut self.rules,
            AgentEvent::Access { .. } => &mut self.access,
            AgentEvent::Alias { .. } => &mut self.alias,
            AgentEvent::ErrorReportsChoice { .. } => &mut self.error_choice,
        };
        *slot = Some(event.clone());
    }

    fn events(&self) -> impl Iterator<Item = &AgentEvent> {
        [
            // Before the status: an app told "online" sends its error reports at
            // once, with the installation ID it takes from this choice.
            &self.error_choice,
            &self.status,
            &self.rules,
            &self.access,
            &self.alias,
            &self.password,
            &self.session,
            &self.recording,
            &self.microphone,
            &self.camera,
            &self.permissions,
            &self.guests,
            &self.incoming,
            &self.camera_request,
            &self.support,
        ].into_iter().flatten()
    }

    /// Nobody can confirm the pending requests any more: they are rejected (the
    /// camera's as "no app").
    fn reject_pending(&self, commands: &mpsc::UnboundedSender<AgentCommand>) {
        if let Some(AgentEvent::Incoming { session_id, .. }) = &self.incoming {
            let _ = commands.send(AgentCommand::Respond { session_id: session_id.clone(), accept: false });
        }
        if let Some(AgentEvent::CameraRequest { request_id, .. }) = &self.camera_request {
            let request_id = request_id.clone();
            let _ = commands.send(AgentCommand::RespondCamera { request_id, accept: false, no_app: true });
        }
    }
}

/// Agent side: forwards events and commands to the connected app. Ends when `events` closes.
///
/// The sign-in screen's agent leaves the channel to the person's agent that
/// starts in the same session after a sign-in there ([`crate::SUCCEEDED`]):
/// otherwise the person's app found the sign-in screen's agent on the pipe, and
/// the person's agent could not create it ("Access is denied") until that one
/// ended. Its events are then handled as without an app until it ends.
#[cfg(windows)]
pub async fn serve(
    server: String,
    mut events: mpsc::UnboundedReceiver<AgentEvent>,
    commands: mpsc::UnboundedSender<AgentCommand>,
) -> Result<()> {
    let mut snapshot = Snapshot::default();
    tokio::select! {
        r = serve_pipe(&server, &mut events, &commands, &mut snapshot) => return r,
        () = next_agent_here() => {}
    }
    info!("the person's agent is starting in this session: the app's channel is left to it");
    snapshot.reject_pending(&commands);
    while let Some(event) = events.recv().await {
        without_app(&event, &mut snapshot, &commands);
    }
    Ok(())
}

/// How often an agent tries again to create its pipe while another process has
/// the name (the agent that leaves, see [`serve`]).
#[cfg(windows)]
const PIPE_RETRY: Duration = Duration::from_millis(500);

/// How long the pipe may stay taken before it is worth a warning: at a sign-in
/// the sign-in screen's agent holds it until it leaves (34 retries logged as
/// warnings on LAB, 2026-12-18), which is expected; longer is not.
#[cfg(windows)]
const PIPE_TAKEN_WARN: Duration = Duration::from_secs(10);

/// How a failure to create the pipe is logged after it has failed since
/// `since` (`warned`: the warning was given): quietly while the agent before
/// may still hold it, a warning once past [`PIPE_TAKEN_WARN`], then every minute.
#[cfg(windows)]
fn pipe_failure_level(since: std::time::Instant, warned: &mut Option<std::time::Instant>) -> tracing::Level {
    let now = std::time::Instant::now();
    if now.duration_since(since) < PIPE_TAKEN_WARN {
        return tracing::Level::DEBUG;
    }
    match *warned {
        Some(at) if now.duration_since(at) < Duration::from_secs(60) => tracing::Level::DEBUG,
        _ => {
            *warned = Some(now);
            tracing::Level::WARN
        }
    }
}

/// Returns once the person's agent starts in this session after the sign-in
/// screen's ([`serve`]); never for any other agent (a person's agent is followed
/// by one in another session, with a pipe of its own).
#[cfg(windows)]
async fn next_agent_here() {
    if !crate::at_signin_screen() {
        return std::future::pending().await;
    }
    while !crate::SUCCEEDED.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(windows)]
async fn serve_pipe(
    server: &str,
    events: &mut mpsc::UnboundedReceiver<AgentEvent>,
    commands: &mpsc::UnboundedSender<AgentCommand>,
    snapshot: &mut Snapshot,
) -> Result<()> {
    let session = current_session();
    let name = pipe_name(session);
    // The first instance is created only if the name is free (no other process has
    // taken it); afterwards a new one is always prepared before using the connected
    // one, so the name stays ours even while an app disconnects.
    let mut first = true;
    let mut next: Option<NamedPipeServer> = None;
    // Failing to create it since, and when that was last a warning.
    let mut failing: Option<std::time::Instant> = None;
    let mut warned = None;
    loop {
        let pipe = match next.take() {
            Some(pipe) => pipe,
            None => match create_pipe(&name, first) {
                Ok(pipe) => {
                    first = false;
                    if let Some(since) = failing.take() {
                        info!(waited_ms = since.elapsed().as_millis() as u64, "{name} created");
                    }
                    warned = None;
                    pipe
                }
                Err(e) => {
                    let since = *failing.get_or_insert_with(std::time::Instant::now);
                    let retry_ms = PIPE_RETRY.as_millis();
                    match pipe_failure_level(since, &mut warned) {
                        tracing::Level::WARN => warn!(
                            failing_s = since.elapsed().as_secs(),
                            "creating {name} failed: {e:#}; retrying in {retry_ms} ms"
                        ),
                        _ => debug!("creating {name} failed: {e:#}; retrying in {retry_ms} ms"),
                    }
                    let pause = tokio::time::sleep(PIPE_RETRY);
                    tokio::pin!(pause);
                    loop {
                        tokio::select! {
                            _ = &mut pause => break,
                            event = events.recv() => {
                                let Some(event) = event else { return Ok(()) };
                                without_app(&event, snapshot, commands);
                            }
                        }
                    }
                    continue;
                }
            },
        };
        // While waiting for the app, events update the state.
        let connected = {
            let connect = pipe.connect();
            tokio::pin!(connect);
            loop {
                tokio::select! {
                    r = &mut connect => break r,
                    event = events.recv() => {
                        let Some(event) = event else { return Ok(()) };
                        without_app(&event, snapshot, commands);
                    }
                }
            }
        };
        next = match create_pipe(&name, false) {
            Ok(pipe) => Some(pipe),
            Err(e) => {
                warn!("next instance of {name}: {e:#}");
                None
            }
        };
        if let Err(e) = connected {
            debug!("app connection failed: {e}");
            continue;
        }
        let mut client_session = u32::MAX;
        let raw = std::os::windows::io::AsRawHandle::as_raw_handle(&pipe);
        let _ = unsafe { GetNamedPipeClientSessionId(HANDLE(raw), &mut client_session) };
        if client_session != session {
            warn!("app from another Windows session ({client_session}) rejected");
            continue;
        }
        info!("app connected");
        if let Err(e) = serve_app(pipe, server, snapshot, events, commands).await {
            debug!("channel with the app: {e:#}");
        }
        info!("app disconnected");
        snapshot.reject_pending(commands);
    }
}

/// Event while no app is connected: it updates the state; a request to confirm is
/// rejected right away, since there is nobody to ask.
fn without_app(event: &AgentEvent, snapshot: &mut Snapshot, commands: &mpsc::UnboundedSender<AgentCommand>) {
    snapshot.apply(event);
    match event {
        AgentEvent::Incoming { .. } => {
            info!("no app open to confirm the request: rejected");
            snapshot.reject_pending(commands);
        }
        AgentEvent::CameraRequest { .. } => {
            info!("no app open to ask about the camera: refused");
            snapshot.reject_pending(commands);
        }
        // Not kept for an app that connects later (AGT-14): at least the log says so.
        AgentEvent::Chat { .. } => info!("chat message from the viewer: no app open to show it"),
        _ => {}
    }
}

async fn serve_app(
    pipe: impl AsyncRead + AsyncWrite,
    server: &str,
    snapshot: &mut Snapshot,
    events: &mut mpsc::UnboundedReceiver<AgentEvent>,
    commands: &mpsc::UnboundedSender<AgentCommand>,
) -> Result<()> {
    let (read, mut write) = tokio::io::split(pipe);
    let mut lines = BufReader::new(read).lines();
    let info = |update_blocked, update_stale| ToApp::Info {
        server: server.to_string(),
        version: env!("CARGO_PKG_VERSION").into(),
        update_blocked,
        update_stale,
    };
    let mut blocked = update_blocked();
    let mut stale = update_stale();
    send_line(&mut write, &info(blocked.clone(), stale.clone())).await?;
    let mut blocked_check = tokio::time::interval(UPDATE_BLOCKED_EVERY);
    blocked_check.tick().await;
    for event in snapshot.events() {
        send_line(&mut write, &ToApp::Event { event: event.clone() }).await?;
    }
    loop {
        tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) => match serde_json::from_str::<AgentCommand>(&line) {
                    Ok(command) => {
                        let _ = commands.send(command);
                    }
                    Err(e) => warn!("invalid command from the app: {e}"),
                },
                None => return Ok(()),
            },
            event = events.recv() => {
                let Some(event) = event else { return Ok(()) };
                snapshot.apply(&event);
                send_line(&mut write, &ToApp::Event { event }).await?;
            }
            _ = blocked_check.tick(), if UPDATE_BLOCKED.get().is_some() || UPDATE_STALE.get().is_some() => {
                let (now_blocked, now_stale) = (update_blocked(), update_stale());
                if now_blocked != blocked || now_stale != stale {
                    (blocked, stale) = (now_blocked, now_stale);
                    send_line(&mut write, &info(blocked.clone(), stale.clone())).await?;
                }
            }
        }
    }
}

/// Pipe for the person of this session ([`pipe_sddl`]). With `first` creation fails
/// if another process already has a pipe with the same name.
#[cfg(windows)]
fn create_pipe(name: &str, first: bool) -> Result<NamedPipeServer> {
    create_pipe_with(name, first, &pipe_sddl())
}

/// Access to the agent's pipes: SYSTEM, administrators (an app started as another,
/// administrator, account) and the person signed in to this session, not the others
/// signed in to the PC. Write access to a pipe includes making another instance of
/// it, which would answer in the agent's place: the programs of the same person can,
/// so the app checks the process too ([`check_server`]).
///
/// With nobody signed in (the sign-in screen) or an unknown account every interactive
/// user, as always before: at a sign-in the session's account can be known only a
/// moment later, and the person's app must not be left out.
#[cfg(windows)]
pub(crate) fn pipe_sddl() -> String {
    let person = session_person().unwrap_or_else(|| "IU".into());
    format!("D:P(A;;GA;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;{person})")
}

/// SID of the person signed in to this session; of this process's own account when it
/// is not the service's.
#[cfg(windows)]
fn session_person() -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    if crate::files::session_without_user() {
        return None;
    }
    let token = match crate::files::session_user_token().ok()? {
        Some(token) => token,
        None => {
            let mut own = HANDLE::default();
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut own) }.ok()?;
            own
        }
    };
    // u64: aligned for the structure, followed by its SID.
    let mut info = [0u64; 32];
    let mut size = 0u32;
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(info.as_mut_ptr().cast()),
            size_of_val(&info) as u32,
            &mut size,
        )
    };
    let _ = unsafe { CloseHandle(token) };
    read.ok()?;
    // SAFETY: just filled in; the SID it points to is in `info`.
    sid_text(unsafe { &*(info.as_ptr() as *const TOKEN_USER) }.User.Sid)
}

/// `S-1-5-...`
#[cfg(windows)]
fn sid_text(sid: windows::Win32::Security::PSID) -> Option<String> {
    let mut text = windows::core::PWSTR::null();
    unsafe { windows::Win32::Security::Authorization::ConvertSidToStringSidW(sid, &mut text) }.ok()?;
    let sid = unsafe { text.to_string() }.ok();
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    sid
}

/// SID of the owner of a pipe, from one of its ends: the account that made its first
/// instance, which no other account can put as an owner.
#[cfg(windows)]
pub(crate) fn pipe_owner(pipe: HANDLE) -> Option<String> {
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows::Win32::Security::{OWNER_SECURITY_INFORMATION, PSID};

    let mut sid = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut sid),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    }
    .ok()
    .ok()?;
    let owner = sid_text(sid);
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    owner
}

/// What the app must find at the other end before it looks at the process: a pipe of
/// its own session, made by SYSTEM (whose objects belong to the administrators).
#[cfg(windows)]
pub(crate) fn check_origin(server_session: u32, own_session: u32, owner: Option<&str>) -> Result<()> {
    if server_session != own_session {
        anyhow::bail!("the local channel is held by a program of another Windows session ({server_session})");
    }
    match owner {
        Some("S-1-5-18" | "S-1-5-32-544") => Ok(()),
        owner => anyhow::bail!(
            "the local channel was not made by the NuviraHub service (account {})",
            owner.unwrap_or("unknown")
        ),
    }
}

/// Pipe with the access rules of `sddl` (see [`create_pipe`]).
#[cfg(windows)]
pub(crate) fn create_pipe_with(name: &str, first: bool, sddl: &str) -> Result<NamedPipeServer> {
    create_pipe_of(name, ServerOptions::new().first_pipe_instance(first), sddl)
}

/// [`create_pipe_with`] and `options` of the pipe.
#[cfg(windows)]
pub(crate) fn create_pipe_of(name: &str, options: &ServerOptions, sddl: &str) -> Result<NamedPipeServer> {
    let sddl = HSTRING::from(sddl);
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, 1, &mut descriptor, None) }
        .context("pipe security descriptor")?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: the attributes are valid for the whole call.
    let pipe = unsafe {
        options.create_with_security_attributes_raw(name, (&raw mut attributes).cast())
    };
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    Ok(pipe?)
}

async fn send_line(write: &mut (impl AsyncWrite + Unpin), msg: &impl Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    write.write_all(&line).await?;
    Ok(())
}

/// App side: connection to the service's agent in its own Windows session.
/// The message channel closes when the agent disconnects.
#[cfg(windows)]
pub fn connect() -> Result<(mpsc::UnboundedReceiver<ToApp>, mpsc::UnboundedSender<AgentCommand>)> {
    let pipe =
        ClientOptions::new().open(pipe_name(current_session())).context("service agent not reachable")?;
    check_server(&pipe)?;
    Ok(channel(pipe))
}

/// Message channel over a connected stream: lines from the agent, commands to it.
fn channel(
    stream: impl AsyncRead + AsyncWrite + Send + 'static,
) -> (mpsc::UnboundedReceiver<ToApp>, mpsc::UnboundedSender<AgentCommand>) {
    let (read, mut write) = tokio::io::split(stream);
    let (to_app_tx, to_app_rx) = mpsc::unbounded_channel();
    let (commands_tx, mut commands_rx) = mpsc::unbounded_channel::<AgentCommand>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(read).lines();
        loop {
            // Also ends as soon as the app stops listening: otherwise the pipe stayed
            // open until the agent's next message, and the agent, still serving this
            // connection, never answered the app's new one.
            let line = tokio::select! {
                line = lines.next_line() => line,
                _ = to_app_tx.closed() => break,
            };
            let Ok(Some(line)) = line else { break };
            match serde_json::from_str::<ToApp>(&line) {
                Ok(msg) => {
                    if to_app_tx.send(msg).is_err() {
                        break;
                    }
                }
                Err(e) => warn!("invalid message from the agent: {e}"),
            }
        }
    });
    tokio::spawn(async move {
        while let Some(command) = commands_rx.recv().await {
            if send_line(&mut write, &command).await.is_err() {
                break;
            }
        }
    });
    (to_app_rx, commands_tx)
}

/// The other end must be the service's agent, not a program that took the pipe name
/// first (malware running as the user), which would otherwise receive the confirmation
/// requests and could fake them, nor one of another person signed in to the PC: the
/// pipe must be of this session and made by SYSTEM ([`check_origin`]). A process of
/// the current user can always be examined by it; the service's agent runs as SYSTEM
/// and Windows does not even let a user query it. So: not accessible means not the
/// user's, and is accepted; accessible means it must be the installed program (in
/// Program Files, where only administrators write) running as SYSTEM.
#[cfg(windows)]
fn check_server(pipe: &tokio::net::windows::named_pipe::NamedPipeClient) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
    };
    use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, GetNamedPipeServerSessionId};
    use windows::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };

    // Tests by hand: both ends are the person's.
    if test_pipe().is_none() {
        let handle = HANDLE(pipe.as_raw_handle());
        let mut session = u32::MAX;
        unsafe { GetNamedPipeServerSessionId(handle, &mut session) }.context("agent session")?;
        check_origin(session, current_session(), pipe_owner(handle).as_deref())?;
    }
    let mut pid = 0u32;
    unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }
        .context("agent process")?;
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => process,
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => return Ok(()),
        Err(e) => return Err(e).context("agent process"),
    };
    let result = (|| {
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut len,
            )
        }
        .context("agent program")?;
        let image = std::path::PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize]));
        if test_pipe().is_some() {
            let own = std::env::current_exe().context("own program")?;
            if !image.to_string_lossy().eq_ignore_ascii_case(&own.to_string_lossy()) {
                anyhow::bail!("the test channel is held by {} instead of this program", image.display());
            }
            return Ok(());
        }
        let expected = std::env::var_os("ProgramFiles")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| r"C:\Program Files".into())
            .join(r"nuvira\nuvira.exe");
        if !image.to_string_lossy().eq_ignore_ascii_case(&expected.to_string_lossy()) {
            anyhow::bail!(
                "the local channel is held by {} instead of the NuviraHub service",
                image.display()
            );
        }
        // An administrator's prompt can open it: the account must still be SYSTEM.
        let mut token = HANDLE::default();
        match unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } {
            Ok(()) => {
                let mut info = [0u8; 256];
                let mut size = 0u32;
                let ok = unsafe {
                    GetTokenInformation(
                        token,
                        TokenUser,
                        Some(info.as_mut_ptr().cast()),
                        info.len() as u32,
                        &mut size,
                    )
                };
                let _ = unsafe { CloseHandle(token) };
                ok.context("agent account")?;
                let user = unsafe { &*(info.as_ptr() as *const TOKEN_USER) };
                if !unsafe { windows::Win32::Security::IsWellKnownSid(user.User.Sid, WinLocalSystemSid) }
                    .as_bool()
                {
                    anyhow::bail!("the local channel is held by a program not running as SYSTEM");
                }
                Ok(())
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(()),
            Err(e) => Err(e).context("agent account"),
        }
    })();
    let _ = unsafe { CloseHandle(process) };
    result
}

// Linux and macOS: the agent of the user service (`nuvira-agent.service` of
// systemd, a LaunchAgent of launchd, see nuvira-service) and the app run as the
// same user. The channel is
// a Unix socket in the user's runtime folder, and each side accepts only a
// process of that same user.

#[cfg(unix)]
fn socket_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(nuvira_transport::identity::data_dir);
    base.join("nuvira").join("agent.sock")
}

/// The user service is installed: the systemd unit on Linux, the LaunchAgent on
/// macOS (see nuvira-service); on Linux also the installation for the whole
/// computer (`nuvira service deploy`, its state file in /etc).
#[cfg(unix)]
pub fn service_installed() -> bool {
    #[cfg(target_os = "macos")]
    const DEFINITION: &str = "Library/LaunchAgents/io.github.nuvira-hub.nuvira.agent.plist";
    #[cfg(not(target_os = "macos"))]
    const DEFINITION: &str = ".config/systemd/user/nuvira-agent.service";
    #[cfg(not(target_os = "macos"))]
    const MANAGED: &str = "/etc/nuvira/managed.json";
    #[cfg(target_os = "macos")]
    const MANAGED: &str = "/Library/Application Support/io.github.nuvira-hub.nuvira/managed.json";
    if std::path::Path::new(MANAGED).exists() {
        return true;
    }
    std::env::var_os("HOME").is_some_and(|home| std::path::Path::new(&home).join(DEFINITION).exists())
}

#[cfg(unix)]
fn same_user(stream: &tokio::net::UnixStream) -> bool {
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    stream.peer_cred().is_ok_and(|cred| cred.uid() == me)
}

/// Agent side: forwards events and commands to the connected app. Ends when `events` closes.
#[cfg(unix)]
pub async fn serve(
    server: String,
    mut events: mpsc::UnboundedReceiver<AgentEvent>,
    commands: mpsc::UnboundedSender<AgentCommand>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let path = socket_path();
    let dir = path.parent().context("socket folder")?;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    // A socket left by an agent that ended without removing it.
    if tokio::net::UnixStream::connect(&path).await.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    let listener = tokio::net::UnixListener::bind(&path).with_context(|| path.display().to_string())?;
    let mut snapshot = Snapshot::default();
    loop {
        let stream = loop {
            tokio::select! {
                r = listener.accept() => match r {
                    Ok((stream, _)) => break stream,
                    Err(e) => debug!("app connection failed: {e}"),
                },
                event = events.recv() => {
                    let Some(event) = event else { return Ok(()) };
                    without_app(&event, &mut snapshot, &commands);
                }
            }
        };
        if !same_user(&stream) {
            warn!("app of another user rejected");
            continue;
        }
        info!("app connected");
        if let Err(e) = serve_app(stream, &server, &mut snapshot, &mut events, &commands).await {
            debug!("channel with the app: {e:#}");
        }
        info!("app disconnected");
        snapshot.reject_pending(&commands);
    }
}

/// App side: connection to the agent of the user service.
#[cfg(unix)]
pub fn connect() -> Result<(mpsc::UnboundedReceiver<ToApp>, mpsc::UnboundedSender<AgentCommand>)> {
    let stream =
        std::os::unix::net::UnixStream::connect(socket_path()).context("service agent not reachable")?;
    stream.set_nonblocking(true)?;
    let stream = tokio::net::UnixStream::from_std(stream)?;
    if !same_user(&stream) {
        anyhow::bail!("the local channel is held by a program of another user");
    }
    Ok(channel(stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The agent of a person (no service): their app connects and is served, both
    /// ways; for an app that expects the service's the pipe is not good.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_pipe_is_for_the_person_of_the_session() {
        let me = session_person().expect("own account");
        assert!(me.starts_with("S-1-5-21-") || me.starts_with("S-1-12-1-"), "{me}");
        assert_eq!(pipe_sddl(), format!("D:P(A;;GA;;;SY)(A;;GRGW;;;BA)(A;;GRGW;;;{me})"));

        let name = format!(r"\\.\pipe\nuvira-agent-test-{}", std::process::id());
        let mut server = create_pipe(&name, true).unwrap();
        // The next instance, always prepared before the first is used.
        let _next = create_pipe(&name, false).unwrap();
        let mut client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        client.write_all(b"hello\n").await.unwrap();
        server.write_all(b"there\n").await.unwrap();
        let (mut there, mut hello) = ([0u8; 6], [0u8; 6]);
        tokio::io::AsyncReadExt::read_exact(&mut client, &mut there).await.unwrap();
        tokio::io::AsyncReadExt::read_exact(&mut server, &mut hello).await.unwrap();
        assert_eq!((&hello, &there), (b"hello\n", b"there\n"));

        let handle = HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(&client));
        let owner = pipe_owner(handle).expect("the app can read the owner");
        let e = match owner.as_str() {
            // Tests run as administrator: refused for the program instead.
            "S-1-5-32-544" => check_server(&client).unwrap_err(),
            _ => {
                assert_eq!(owner, me);
                check_origin(current_session(), current_session(), Some(&owner)).unwrap_err()
            }
        };
        assert!(format!("{e:#}").contains("the local channel"), "{e:#}");
        assert!(check_server(&client).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn the_app_accepts_only_the_service_of_its_session() {
        for owner in ["S-1-5-18", "S-1-5-32-544"] {
            assert!(check_origin(2, 2, Some(owner)).is_ok());
            assert!(check_origin(3, 2, Some(owner)).is_err(), "another session's agent");
        }
        assert!(check_origin(2, 2, Some("S-1-5-21-1-2-3-1001")).is_err());
        assert!(check_origin(2, 2, None).is_err());
    }

    /// The pipe taken by the agent before (a sign-in) is quiet for 10 s, then a
    /// warning, then one a minute.
    #[cfg(windows)]
    #[test]
    fn a_pipe_taken_for_long_is_a_warning() {
        let now = std::time::Instant::now();
        let mut warned = None;
        assert_eq!(pipe_failure_level(now, &mut warned), tracing::Level::DEBUG);
        assert!(warned.is_none());
        let long_ago = now.checked_sub(PIPE_TAKEN_WARN).unwrap();
        assert_eq!(pipe_failure_level(long_ago, &mut warned), tracing::Level::WARN);
        assert_eq!(pipe_failure_level(long_ago, &mut warned), tracing::Level::DEBUG, "once a minute");
        warned = warned.and_then(|w| w.checked_sub(Duration::from_secs(61)));
        assert_eq!(pipe_failure_level(long_ago, &mut warned), tracing::Level::WARN);
    }

    /// The app is not told about a blocked version that is already installed (by
    /// hand from the website) or older; a newer one it is.
    #[test]
    fn installed_version_is_not_blocked() {
        assert_eq!(still_blocked(nuvira_update::CURRENT), None);
        assert_eq!(still_blocked("0.1.0"), None);
        assert_eq!(still_blocked(""), None);
        assert_eq!(still_blocked("999.0.0").as_deref(), Some("999.0.0"));
    }

    /// The update crate's public host is the public server (APP-1: its updates
    /// go over HTTPS).
    #[test]
    fn public_update_host_is_the_public_server() {
        assert_eq!(nuvira_update::PUBLIC_HOST, nuvira_transport::signal::PUBLIC_SERVER);
        assert_eq!(
            nuvira_update::update_base(nuvira_transport::signal::server_or_public(""), None),
            nuvira_update::PUBLIC_UPDATES
        );
    }

    #[test]
    fn messages_round_trip() {
        let msg =
            ToApp::Event { event: AgentEvent::Online { device_id: "123456789".into(), websocket: false } };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(
            json,
            r#"{"type":"event","event":{"event":"online","device_id":"123456789","websocket":false}}"#
        );
        assert!(matches!(serde_json::from_str::<ToApp>(&json).unwrap(), ToApp::Event { .. }));
        // Info of an older agent (no update_blocked), and no field when there is
        // nothing to say (older apps read it as before).
        let old: ToApp = serde_json::from_str(r#"{"type":"info","server":"s","version":"0.22.2"}"#).unwrap();
        assert!(matches!(old, ToApp::Info { update_blocked: None, .. }));
        let none = serde_json::to_string(&ToApp::Info {
            server: "s".into(),
            version: "1".into(),
            update_blocked: None,
            update_stale: None,
        })
        .unwrap();
        assert!(!none.contains("update_blocked"));
        let some = ToApp::Info {
            server: "s".into(),
            version: "1".into(),
            update_blocked: Some("0.22.4".into()),
            update_stale: None,
        };
        let back: ToApp = serde_json::from_str(&serde_json::to_string(&some).unwrap()).unwrap();
        assert!(matches!(back, ToApp::Info { update_blocked: Some(v), .. } if v == "0.22.4"));
        let command: AgentCommand =
            serde_json::from_str(r#"{"command":"respond","session_id":"s","accept":true}"#).unwrap();
        assert!(matches!(command, AgentCommand::Respond { accept: true, .. }));
        let command: AgentCommand = serde_json::from_str(r#"{"command":"allow_privacy","allow":false}"#).unwrap();
        assert!(matches!(command, AgentCommand::AllowPrivacy { allow: false }));
        // A support request of an older app (no person) and of a newer one; an
        // older agent ignores the fields it does not know.
        let command: AgentCommand =
            serde_json::from_str(r#"{"command":"request_support","message":"m","invite":""}"#).unwrap();
        assert!(matches!(command, AgentCommand::RequestSupport { user_name, user_email, .. }
            if user_name.is_empty() && user_email.is_empty()));
        let json = serde_json::to_string(&AgentCommand::RequestSupport {
            message: "m".into(),
            invite: String::new(),
            user_name: "Anna".into(),
            user_email: "anna@example.com".into(),
        })
        .unwrap();
        let command: AgentCommand = serde_json::from_str(&json).unwrap();
        assert!(matches!(command, AgentCommand::RequestSupport { user_name, user_email, .. }
            if user_name == "Anna" && user_email == "anna@example.com"));
        // The command as an agent of 0.99.8 knew it: the new fields are ignored.
        #[derive(serde::Deserialize)]
        #[serde(tag = "command", rename_all = "snake_case")]
        enum OldCommand {
            RequestSupport {
                message: String,
                #[serde(default)]
                invite: String,
            },
        }
        let OldCommand::RequestSupport { message, invite } = serde_json::from_str(&json).unwrap();
        assert_eq!((message.as_str(), invite.as_str()), ("m", ""));
    }

    /// System tools (S2): the new fields, event and command, both ways with older
    /// apps and agents.
    #[test]
    fn system_tools_round_trip() {
        // From an older agent: no no_screen, read as false.
        let old = r#"{"type":"event","event":{"event":"incoming","session_id":"s","viewer_id":"1","viewer_name":"T"}}"#;
        let ToApp::Event { event: AgentEvent::Incoming { no_screen, .. } } =
            serde_json::from_str(old).unwrap()
        else {
            panic!("not an incoming request")
        };
        assert!(!no_screen);
        let old =
            r#"{"event":"session_started","viewer_id":"1","viewer_name":"T","direct":true,"terminal":true}"#;
        let AgentEvent::SessionStarted { terminal, no_screen, .. } = serde_json::from_str(old).unwrap()
        else {
            panic!("not a session")
        };
        assert!(terminal && !no_screen);
        // From this agent.
        let event = AgentEvent::Incoming {
            session_id: "s".into(),
            viewer_id: "1".into(),
            viewer_name: "T".into(),
            support: false,
            local: false,
            no_screen: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(matches!(serde_json::from_str(&json).unwrap(), AgentEvent::Incoming { no_screen: true, .. }));
        // An older app ignores the field it does not know.
        #[derive(serde::Deserialize)]
        #[serde(tag = "event", rename_all = "snake_case")]
        enum OldEvent {
            Incoming { session_id: String },
        }
        let OldEvent::Incoming { session_id } = serde_json::from_str(&json).unwrap();
        assert_eq!(session_id, "s");
        let event = AgentEvent::SessionStarted {
            viewer_id: "1".into(),
            viewer_name: "T".into(),
            direct: false,
            terminal: true,
            no_screen: true,
            reconnected: false,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""no_screen":true"#));
        assert!(matches!(
            serde_json::from_str(&json).unwrap(),
            AgentEvent::SessionStarted { no_screen: true, .. }
        ));
        let event = AgentEvent::SystemAction { what: "service_stopped".into(), name: "Print Spooler".into() };
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(json, r#"{"event":"system_action","what":"service_stopped","name":"Print Spooler"}"#);
        assert!(matches!(serde_json::from_str(&json).unwrap(),
            AgentEvent::SystemAction { what, name } if what == "service_stopped" && name == "Print Spooler"));
        // Only for the app connected at that moment: not repeated to a later one.
        let mut snapshot = Snapshot::default();
        snapshot.apply(&event);
        assert_eq!(snapshot.events().count(), 0);
        // The setting.
        let json = serde_json::to_string(&AgentCommand::AllowSystemTools { allow: false }).unwrap();
        assert_eq!(json, r#"{"command":"allow_system_tools","allow":false}"#);
        assert!(matches!(
            serde_json::from_str(&json).unwrap(),
            AgentCommand::AllowSystemTools { allow: false }
        ));
    }

    /// Remote camera (S5): the question, its end and the view, both ways with
    /// older apps and agents; repeated to an app that connects; refused with no app.
    #[test]
    fn camera_round_trip() {
        let request = AgentEvent::CameraRequest {
            request_id: "s.camera.1".into(),
            session_id: "s".into(),
            viewer_id: "123456789".into(),
            viewer_name: "Tech".into(),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert_eq!(
            json,
            r#"{"event":"camera_request","request_id":"s.camera.1","session_id":"s","viewer_id":"123456789","viewer_name":"Tech"}"#
        );
        assert!(matches!(serde_json::from_str(&json).unwrap(),
            AgentEvent::CameraRequest { request_id, .. } if request_id == "s.camera.1"));
        let closed = AgentEvent::CameraRequestClosed { request_id: "s.camera.1".into() };
        let json = serde_json::to_string(&closed).unwrap();
        assert_eq!(json, r#"{"event":"camera_request_closed","request_id":"s.camera.1"}"#);
        let on = AgentEvent::Camera { on: true, viewer_name: "Tech".into() };
        let json = serde_json::to_string(&on).unwrap();
        assert_eq!(json, r#"{"event":"camera","on":true,"viewer_name":"Tech"}"#);
        // Without the name (#[serde(default)]).
        assert!(matches!(serde_json::from_str(r#"{"event":"camera","on":false}"#).unwrap(),
            AgentEvent::Camera { on: false, viewer_name } if viewer_name.is_empty()));
        // An older app does not know them: that line only is not read (the
        // channel logs it and goes on), as with every new event.
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "event", rename_all = "snake_case")]
        enum OldEvent {
            Chat {
                #[allow(dead_code)]
                text: String,
            },
        }
        assert!(serde_json::from_str::<OldEvent>(&json).is_err());
        assert!(matches!(
            serde_json::from_str::<OldEvent>(r#"{"event":"chat","text":"x"}"#),
            Ok(OldEvent::Chat { .. })
        ));

        // The commands.
        let json = serde_json::to_string(&AgentCommand::RespondCamera {
            request_id: "s.camera.1".into(),
            accept: true,
            no_app: false,
        })
        .unwrap();
        assert_eq!(json, r#"{"command":"respond_camera","request_id":"s.camera.1","accept":true}"#);
        assert!(matches!(
            serde_json::from_str(&json).unwrap(),
            AgentCommand::RespondCamera { accept: true, no_app: false, .. }
        ));
        let json = r#"{"command":"respond_camera","request_id":"r","accept":false,"no_app":true}"#;
        assert!(matches!(
            serde_json::from_str(json).unwrap(),
            AgentCommand::RespondCamera { no_app: true, .. }
        ));
        let json = serde_json::to_string(&AgentCommand::AllowCamera { allow: false }).unwrap();
        assert_eq!(json, r#"{"command":"allow_camera","allow":false}"#);
        assert!(matches!(serde_json::from_str(&json).unwrap(), AgentCommand::AllowCamera { allow: false }));

        // Repeated to an app that connects during the question and the view.
        let mut snapshot = Snapshot::default();
        snapshot.apply(&request);
        snapshot.apply(&on);
        let kinds: Vec<String> = snapshot.events().map(|e| format!("{e:?}")).collect();
        assert!(kinds.iter().any(|e| e.starts_with("CameraRequest {")), "{kinds:?}");
        assert!(kinds.iter().any(|e| e.starts_with("Camera {")), "{kinds:?}");
        // Another question's end leaves this one; its own clears it.
        snapshot.apply(&AgentEvent::CameraRequestClosed { request_id: "other".into() });
        assert!(snapshot.camera_request.is_some());
        snapshot.apply(&closed);
        assert!(snapshot.camera_request.is_none());
        // The app closes during a question: refused as "no app".
        snapshot.apply(&request);
        let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
        snapshot.reject_pending(&commands_tx);
        assert!(matches!(commands_rx.try_recv(),
            Ok(AgentCommand::RespondCamera { request_id, accept: false, no_app: true }) if request_id == "s.camera.1"));
        // No app at all: refused at once.
        let mut snapshot = Snapshot::default();
        without_app(&request, &mut snapshot, &commands_tx);
        assert!(matches!(commands_rx.try_recv(), Ok(AgentCommand::RespondCamera { no_app: true, .. })));
        // The session ends: nothing of the camera left.
        snapshot.apply(&on);
        snapshot.apply(&AgentEvent::SessionEnded { error: None });
        assert!(snapshot.camera.is_none() && snapshot.camera_request.is_none());
        assert_eq!(snapshot.events().count(), 0);
    }

    /// Saved credentials (S6): the notice for the strip, both ways, never kept
    /// for an app that connects later (it was a moment).
    #[test]
    fn credential_typed_round_trip() {
        let event = AgentEvent::CredentialTyped {
            viewer_name: "Tech PC".into(),
            account: "Anna".into(),
            name: "Studio – local admin".into(),
            ok: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(
            json,
            r#"{"event":"credential_typed","viewer_name":"Tech PC","account":"Anna","name":"Studio – local admin","ok":true}"#
        );
        assert!(matches!(serde_json::from_str(&json).unwrap(),
            AgentEvent::CredentialTyped { account, name, ok: true, .. }
                if account == "Anna" && name.starts_with("Studio")));
        let mut snapshot = Snapshot::default();
        snapshot.apply(&event);
        assert_eq!(snapshot.events().count(), 0);
    }

    /// The technician reconnected after a network loss: the app connected then is
    /// told, one opened later sees the session only.
    #[test]
    fn a_reconnection_is_told_once() {
        let event = AgentEvent::SessionStarted {
            viewer_id: "1".into(),
            viewer_name: "T".into(),
            direct: true,
            terminal: false,
            no_screen: false,
            reconnected: true,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""reconnected":true"#));
        let mut snapshot = Snapshot::default();
        snapshot.apply(&event);
        let kept: Vec<_> = snapshot.events().collect();
        assert!(matches!(kept.as_slice(), [AgentEvent::SessionStarted { reconnected: false, viewer_id, .. }] if viewer_id == "1"));
        // An older app's JSON (no field): not a reconnection.
        let old = r#"{"event":"session_started","viewer_id":"1","viewer_name":"T","direct":true}"#;
        assert!(matches!(serde_json::from_str(old).unwrap(), AgentEvent::SessionStarted { reconnected: false, .. }));
    }
}

#[cfg(test)]
mod error_report_messages {
    use super::Snapshot;
    use crate::{AgentCommand, AgentEvent, ErrorReportItem};

    /// Error reports through the local channel: the app's choice and reports to
    /// the service's agent, its answer back; an older agent only warns about them.
    #[test]
    fn through_the_local_channel() {
        let choice = AgentCommand::ErrorReportsChoice {
            send: true,
            project: false,
            stored: false,
            installation: String::new(),
        };
        let json = serde_json::to_string(&choice).unwrap();
        assert_eq!(json, r#"{"command":"error_reports_choice","send":true,"project":false}"#);
        let item = ErrorReportItem {
            id: "abc".into(),
            component: "viewer".into(),
            version: "0.99.9".into(),
            os: "Windows 10.0.26300 x86_64".into(),
            time: 1_796_379_330,
            message: "m".into(),
            location: "l".into(),
            text: "t".into(),
        };
        let json = serde_json::to_string(&AgentCommand::SendErrorReports { reports: vec![item.clone()] }).unwrap();
        match serde_json::from_str(&json).unwrap() {
            AgentCommand::SendErrorReports { reports } => assert_eq!(reports, vec![item]),
            other => panic!("{other:?}"),
        }
        // A choice without "project" (an older app would never send one, but a hand-made line).
        let c: AgentCommand = serde_json::from_str(r#"{"command":"error_reports_choice","send":true}"#).unwrap();
        assert!(matches!(
            c,
            AgentCommand::ErrorReportsChoice { send: true, project: false, stored: false, .. }
        ));
        // The app's stored choice at a connection, and the installation's back.
        let choice = AgentCommand::ErrorReportsChoice {
            send: true,
            project: false,
            stored: true,
            installation: String::new(),
        };
        let json = serde_json::to_string(&choice).unwrap();
        assert_eq!(json, r#"{"command":"error_reports_choice","send":true,"project":false,"stored":true}"#);
        let choice = AgentEvent::ErrorReportsChoice {
            send: true,
            project: true,
            installer: true,
            installation: "ab12".into(),
        };
        let json = serde_json::to_string(&choice).unwrap();
        let expected = concat!(
            r#"{"event":"error_reports_choice","send":true,"project":true,"#,
            r#""installer":true,"installation":"ab12"}"#
        );
        assert_eq!(json, expected);
        match serde_json::from_str(&json).unwrap() {
            AgentEvent::ErrorReportsChoice { installation, .. } => assert_eq!(installation, "ab12"),
            other => panic!("{other:?}"),
        }
        // Repeated to an app that connects before the status: told "online", it
        // sends its reports at once with the ID of this choice.
        let mut snapshot = Snapshot::default();
        snapshot.apply(&AgentEvent::Online { device_id: "123456789".into(), websocket: false });
        snapshot.apply(&choice);
        let first = snapshot.events().next().map(|e| format!("{e:?}")).unwrap_or_default();
        assert!(first.starts_with("ErrorReportsChoice {"), "{first}");
        let json = serde_json::to_string(&AgentEvent::ErrorReportStored { id: "abc".into() }).unwrap();
        assert!(matches!(serde_json::from_str(&json).unwrap(), AgentEvent::ErrorReportStored { id } if id == "abc"));
        let choice = AgentEvent::ErrorReportsChoice {
            send: true,
            project: false,
            installer: false,
            installation: String::new(),
        };
        let json = serde_json::to_string(&choice).unwrap();
        assert_eq!(json, r#"{"event":"error_reports_choice","send":true,"project":false}"#);
        // The rules of an older agent (no error_rules): the person decides.
        let old = r#"{"event":"rules","recording_required":false}"#;
        match serde_json::from_str(old).unwrap() {
            AgentEvent::Rules { error_rules, .. } => assert_eq!(error_rules, nuvira_reports::Rules::default()),
            other => panic!("{other:?}"),
        }
    }
}
