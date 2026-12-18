//! Running as a service: dialogue with the service manager and the loop that keeps
//! an agent running in the console session.
//!
//! The loop checks the active session every half second: at every change
//! (disconnection, user switch) the agent is asked to leave (it closes its
//! sessions so that their viewers connect again), closed, and restarted in the
//! new one. After a sign-out it is restarted once the sign-in screen's session
//! takes the console.
//! If the agent ends on its own it is restarted, waiting longer and longer if it
//! keeps failing right away (up to 30 s).

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{error, info, warn};
use windows::Win32::Foundation::{CloseHandle, ERROR_CALL_NOT_IMPLEMENTED, HANDLE, NO_ERROR, WAIT_OBJECT_0};
use windows::Win32::Security::Authentication::Identity::SendSAS;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, PWSTR};

use crate::config::{self, ServiceConfig};
use crate::launch::{self, AgentProcess};

/// Exit code of a process closed by the system at the end of its session.
const DBG_TERMINATE_PROCESS: u32 = 0x4001_0004;
/// Exit code of the sign-in screen's agent when someone signed in to its session
/// (`SIGNED_IN_EXIT` in nuvira-agent): started again at once, for that person.
const AGENT_SIGNED_IN: u32 = 75;
/// Exit code of the agent of a person's session when the person signed out
/// (`SIGNED_OUT_EXIT` in nuvira-agent): started again once the sign-in screen's
/// session takes the console ([`SessionEnding`]).
const AGENT_SIGNED_OUT: u32 = 76;
/// Exit code of the sign-in screen's agent when its session left the console (a
/// switch back to a session already open; `SIGNIN_GONE_EXIT` in nuvira-agent): it
/// closed its sessions before Windows ended it, and the agent starts again at once
/// in the session that has the console.
const AGENT_SIGNIN_GONE: u32 = 77;

/// How long the agent that leaves keeps its viewers while the next one starts
/// and registers on the server ([`take_over`]): it takes 3-4 s.
const TAKE_OVER_WAIT: Duration = Duration::from_secs(15);

/// How long the service waits, after its agent was ended by a sign-out, for the
/// session to leave the console before it starts the agent there again: a
/// sign-out can take 20 s and more (seen 23 s on PC-LABORATORIO), and an agent
/// started in a session that is ending is ended again at once.
const SIGN_OUT_WAIT: Duration = Duration::from_secs(60);

/// How long the service waits, after the sign-in screen's agent left because its
/// session left the console ([`AGENT_SIGNIN_GONE`]), before it would start the
/// agent in that session again: Windows ends it within a second; should it stay
/// on the console after all, the agent comes back there after this.
const SIGNIN_GONE_WAIT: Duration = Duration::from_secs(5);

/// How long the agent keeps its viewers while the console has no session (a
/// user switch in progress) before it leaves.
const NO_SESSION_WAIT: Duration = Duration::from_secs(5);

/// The session of an agent that ended with it (a sign-out, or closed by Windows):
/// the agent is not started there again while it is still the one to show, for
/// up to `wait` (Windows creates the sign-in screen's session once the old one
/// is gone: an agent started in the old one was closed again by Windows a moment
/// later, and the next one came 3 s after that).
struct SessionEnding {
    session: u32,
    since: Instant,
    wait: Duration,
}

impl SessionEnding {
    /// Whether to wait before starting the agent in `session` at `now`.
    fn holds(&self, session: u32, now: Instant) -> bool {
        session == self.session && now.saturating_duration_since(self.since) < self.wait
    }
}

static STOP: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Hands the thread over to the service manager, which calls [`service_main`]. Returns when the service stops.
pub fn dispatch() -> Result<()> {
    let mut name: Vec<u16> = config::SERVICE_NAME.encode_utf16().chain(Some(0)).collect();
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .context("StartServiceCtrlDispatcher: `run` is reserved for the service manager, use `install`")
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let handle = match unsafe {
        RegisterServiceCtrlHandlerExW(&HSTRING::from(config::SERVICE_NAME), Some(handler), None)
    } {
        Ok(h) => h,
        Err(e) => {
            error!("RegisterServiceCtrlHandlerEx: {e}");
            return;
        }
    };
    STATUS.store(handle.0, Ordering::Relaxed);
    set_status(SERVICE_START_PENDING, 0);
    set_status(SERVICE_RUNNING, 0);
    info!("service started");
    // Running: a rescue task left by an update is no longer needed.
    crate::install::remove_rescue();
    // After a while online the program is known to work: it becomes the backup.
    std::thread::spawn(|| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while std::time::Instant::now() < deadline {
            if STOP.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        if !config::online_path().exists() {
            warn!("not online after 2 minutes: the program is not backed up");
            return;
        }
        match crate::install::refresh_backup() {
            Ok(()) => info!("program backup up to date"),
            Err(e) => warn!("program backup: {e:#}"),
        }
    });
    let code = match run() {
        Ok(()) => 0,
        Err(e) => {
            error!("service ended with an error: {e:#}");
            1
        }
    };
    info!("service stopped");
    set_status(SERVICE_STOPPED, code);
}

unsafe extern "system" fn handler(
    control: u32,
    _event: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::Relaxed);
            set_status(SERVICE_STOP_PENDING, 0);
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

fn set_status(state: SERVICE_STATUS_CURRENT_STATE, exit_code: u32) {
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if pending { 10_000 } else { 0 },
    };
    let handle = SERVICE_STATUS_HANDLE(STATUS.load(Ordering::Relaxed));
    if let Err(e) = unsafe { SetServiceStatus(handle, &status) } {
        warn!("SetServiceStatus: {e}");
    }
}

/// Event the agent uses to ask for Ctrl+Alt+Del (same name in nuvira-input).
const SAS_EVENT: &str = r"Global\nuvira-sas";

/// Thread that performs Ctrl+Alt+Del when the agent signals [`SAS_EVENT`]. Windows
/// accepts `SendSAS` only from a service, not from the agent even though it is SYSTEM.
/// The event created by SYSTEM, with the default security, can be signalled only by SYSTEM.
fn sas_listener() -> Option<std::thread::JoinHandle<()>> {
    let event = match unsafe { CreateEventW(None, false, false, &HSTRING::from(SAS_EVENT)) } {
        Ok(event) => event,
        Err(e) => {
            warn!("Ctrl+Alt+Del not available: CreateEvent: {e}");
            return None;
        }
    };
    // HANDLE is not Send: it goes to the thread as a number.
    let raw = event.0 as usize;
    let thread = std::thread::Builder::new().name("ctrl-alt-canc".into()).spawn(move || {
        let event = HANDLE(raw as *mut c_void);
        while !STOP.load(Ordering::Relaxed) {
            if unsafe { WaitForSingleObject(event, 500) } == WAIT_OBJECT_0 {
                // SendSAS reaches the console only: in a Remote Desktop session the
                // shell's Windows Security screen instead.
                match crate::launch::active_session().filter(|&s| crate::launch::is_remote(s)) {
                    Some(session) => {
                        info!(session, "Ctrl+Alt+Del requested by the agent: Windows Security of the Remote Desktop session");
                        if let Err(e) = crate::launch::windows_security_in(session) {
                            warn!("Windows Security not opened: {e:#}");
                        }
                    }
                    None => {
                        info!("Ctrl+Alt+Del requested by the agent");
                        unsafe { SendSAS(false) };
                    }
                }
            }
        }
        let _ = unsafe { CloseHandle(event) };
    });
    thread.ok()
}

fn agent_args(config: &ServiceConfig) -> String {
    let mut args = format!(
        "--ipc --server \"{}\" --transport {} --identity \"{}\" --fingerprint-file \"{}\" --busy-file \"{}\"",
        config.server,
        config.transport,
        config::identity_path().display(),
        config::online_path().display(),
        config::busy_path().display()
    );
    if let Some(key) = &config.server_key {
        args += &format!(" --server-key {key}");
    }
    if let Some(url) = &config.server_ws {
        args += &format!(" --server-ws \"{url}\"");
    }
    args
}

/// Group Policy refreshes the policies every 90 minutes or so: when NuviraHub's change
/// the process ends, and the service manager starts it again within seconds (its
/// failure actions) with the new settings in place (see `run_service`). Setting them
/// again in a running process would mean changing its environment, which the agent
/// inherits, from more than one thread.
fn watch_policies() {
    let applied = crate::policy::read();
    let _ = std::thread::Builder::new().name("policies".into()).spawn(move || {
        while !STOP.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(60));
            if !crate::policy::read().same_for_service(&applied) {
                warn!("the organisation's policies for NuviraHub changed: starting again with them");
                std::process::exit(3);
            }
        }
    });
}

fn run() -> Result<()> {
    let config = ServiceConfig::load()?;
    let args = format!("agent {}", agent_args(&config));
    let exe = std::env::current_exe()?;
    let data = config::data_dir();
    let _sas = sas_listener();
    let _updates = crate::update::spawn(&STOP);
    watch_policies();
    crate::profile::spawn(&STOP, (&config).into());

    let mut agent: Option<AgentProcess> = None;
    let mut backoff = Duration::from_secs(1);
    let mut next_start = Instant::now();
    let mut ending: Option<SessionEnding> = None;
    let mut no_session: Option<Instant> = None;
    while !STOP.load(Ordering::Relaxed) {
        let session = crate::launch::active_session();
        // During a user switch the console has no session for a moment: the
        // agent keeps its viewers until the next session is known (at most
        // NO_SESSION_WAIT).
        if session.is_none() && agent.as_ref().is_some_and(|a| a.wait(Duration::ZERO).is_none()) {
            let since = *no_session.get_or_insert_with(Instant::now);
            if since.elapsed() < NO_SESSION_WAIT {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        } else {
            no_session = None;
        }
        if let Some(running) = &agent {
            // Someone signed in to the sign-in screen's own session (a first
            // sign-in at the console): the person's agent takes over.
            let signed_in =
                running.signin && session == Some(running.session) && launch::has_user(running.session);
            if Some(running.session) != session || signed_in {
                let Some(running) = agent.take() else { continue };
                match session {
                    // The sign-in screen's session ends with its screen (a user
                    // switch back to a session already open): Windows ends its
                    // processes less than a second later, so it leaves at once.
                    Some(next) if !running.signin || signed_in => {
                        info!(
                            "console session changed ({} → {next}, someone signed in: {signed_in}): the next agent starts before this one leaves",
                            running.session
                        );
                        agent = take_over(running, next, &exe, &args, &data);
                        if agent.is_none() {
                            next_start = Instant::now() + Duration::from_secs(5);
                        }
                    }
                    _ => {
                        info!(
                            "console session changed ({} → {session:?}): restarting the agent",
                            running.session
                        );
                        running.stop();
                        next_start = Instant::now();
                    }
                }
                continue;
            }
            if let Some(code) = running.wait(Duration::from_millis(500)) {
                if code == AGENT_SIGNIN_GONE {
                    info!(
                        "the sign-in screen's session {} left the console: the agent starts in the next one",
                        running.session
                    );
                    // Not again in the session Windows is ending, whatever the
                    // console said a moment ago.
                    ending = Some(SessionEnding {
                        session: running.session,
                        since: Instant::now(),
                        wait: SIGNIN_GONE_WAIT,
                    });
                    agent = None;
                    backoff = Duration::from_secs(1);
                    next_start = Instant::now();
                    continue;
                }
                if code == AGENT_SIGNED_IN {
                    info!("someone signed in to session {}: starting the agent again", running.session);
                    agent = None;
                    backoff = Duration::from_secs(1);
                    next_start = Instant::now();
                    continue;
                }
                if code == AGENT_SIGNED_OUT {
                    info!(
                        "the person signed out of session {}: the agent starts again on the sign-in screen",
                        running.session
                    );
                    ending = Some(SessionEnding {
                        session: running.session,
                        since: Instant::now(),
                        wait: SIGN_OUT_WAIT,
                    });
                    agent = None;
                    backoff = Duration::from_secs(1);
                    next_start = Instant::now();
                    continue;
                }
                if code == DBG_TERMINATE_PROCESS {
                    // Closed by Windows: end of the session or shutdown, which closes the sessions
                    // before stopping the services. It is not a crash: if it is a shutdown the stop
                    // comes shortly, otherwise it starts again in the new session.
                    info!("agent closed by Windows (end of session or shutdown)");
                    ending = Some(SessionEnding {
                        session: running.session,
                        since: Instant::now(),
                        wait: SIGN_OUT_WAIT,
                    });
                    agent = None;
                    next_start = Instant::now() + Duration::from_secs(1);
                    continue;
                }
                let lived = running.started.elapsed();
                // If it ran for a long time it restarts right away, otherwise it waits longer.
                backoff = if lived > Duration::from_secs(60) {
                    Duration::from_secs(1)
                } else {
                    (backoff * 2).min(Duration::from_secs(30))
                };
                warn!(
                    "agent ended with code {code} after {} s: restarting in {} s",
                    lived.as_secs(),
                    backoff.as_secs()
                );
                agent = None;
                next_start = Instant::now() + backoff;
            }
            continue;
        }
        if let (Some(session), Some(e)) = (session, &ending) {
            if e.holds(session, Instant::now()) {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            if session == e.session {
                warn!(
                    session,
                    "the session that was ending is still the one to show: the agent starts there"
                );
            }
            ending = None;
        }
        match session {
            Some(session) if Instant::now() >= next_start => {
                config::rotate_log(&config::agent_log(), 10 << 20);
                match AgentProcess::spawn(session, &exe, &args, &config::agent_log(), &data) {
                    Ok(started) => {
                        info!("agent started in session {session}");
                        agent = Some(started);
                    }
                    Err(e) => {
                        warn!("starting the agent failed: {e:#}; retrying in 5 s");
                        next_start = Instant::now() + Duration::from_secs(5);
                    }
                }
            }
            _ => std::thread::sleep(Duration::from_millis(500)),
        }
    }
    if let Some(running) = agent {
        running.stop();
    }
    Ok(())
}

/// The agent of the session to show starts while `running` still serves its
/// viewers; once it is registered on the server and has started its encoder
/// once (the agent's `signout::registered`; at most [`TAKE_OVER_WAIT`], or
/// `running` ended meanwhile) `running` leaves, and its viewers connect again to
/// it at once: the picture stops for about the time they take to connect.
/// `running` is told first not to register again once the next agent took its
/// place on the server. `None` if the next agent could not start (`running`
/// leaves anyway).
fn take_over(
    running: AgentProcess,
    session: u32,
    exe: &Path,
    args: &str,
    data: &Path,
) -> Option<AgentProcess> {
    running.succeeded();
    config::rotate_log(&config::agent_log(), 10 << 20);
    let next = match AgentProcess::spawn(session, exe, args, &config::agent_log(), data) {
        Ok(next) => next,
        Err(e) => {
            warn!("starting the agent failed: {e:#}; retrying in 5 s");
            running.stop();
            return None;
        }
    };
    info!("agent started in session {session}");
    let since = Instant::now();
    let ready = loop {
        if next.ready() {
            break true;
        }
        if STOP.load(Ordering::Relaxed)
            || since.elapsed() >= TAKE_OVER_WAIT
            || running.wait(Duration::from_millis(100)).is_some()
            || next.wait(Duration::ZERO).is_some()
        {
            break false;
        }
    };
    info!(ready, waited_ms = since.elapsed().as_millis() as u64, "the previous agent leaves");
    running.stop();
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the session that is ending, and only for a while.
    #[test]
    fn waits_for_the_next_session() {
        let since = Instant::now();
        let e = SessionEnding { session: 3, since, wait: Duration::from_secs(20) };
        assert!(e.holds(3, since + Duration::from_secs(5)));
        assert!(!e.holds(4, since + Duration::from_secs(1)), "the sign-in screen's session");
        assert!(!e.holds(3, since + Duration::from_secs(20)), "not for ever");
    }
}
