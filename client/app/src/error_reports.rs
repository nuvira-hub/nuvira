//! Error reports in the app (nuvira-pro docs/internal/55-error-reports.md, layers
//! 2 and 3): the switches of the settings ("Send error reports", "Also send them
//! to the NuviraHub developers"), locked when an administrator decides; the
//! question at the first start on macOS and Linux (their packages have no page);
//! and the sending of this person's crash files: to the developers directly
//! (with that consent), to the device's server through the agent (the app's own
//! or the service's), which answers for each one the server kept.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use nuvira_agent::AgentCommand;
use nuvira_reports::{Choice, Effective, Rules, consent, queue};
use serde::Serialize;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_opener::OpenerExt;
use tracing::{info, warn};

use crate::NuviraApp;

/// What the settings show.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ErrorReportsUi {
    pub(crate) send: bool,
    pub(crate) project: bool,
    /// Set by an administrator (the computer's policies or the server's rules).
    pub(crate) send_locked: bool,
    pub(crate) project_locked: bool,
    /// Crash files not sent anywhere yet.
    pub(crate) unsent: usize,
    /// Ask at the first start (macOS, Linux).
    pub(crate) ask: bool,
}

/// The server's rules, from the agent (unknown: the person decides).
static SERVER_RULES: Mutex<Rules> =
    Mutex::new(Rules { send: nuvira_reports::Rule::User, project: nuvira_reports::Rule::User });
/// Reports handed to the agent and not yet kept by the server: ID → file name.
static HANDED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn data_dir() -> std::path::PathBuf {
    nuvira_transport::identity::data_dir()
}

fn crash_dir() -> std::path::PathBuf {
    nuvira_reports::crash_dir(&data_dir())
}

/// The installer's choice (the service's copy), the first time.
fn installed_choice() -> Option<Choice> {
    #[cfg(windows)]
    return Choice::load(&nuvira_service::service_data_dir());
    #[cfg(not(windows))]
    None
}

/// The person's choice; none yet: the installer's.
fn choice() -> Option<Choice> {
    Choice::load(&data_dir()).or_else(installed_choice)
}

pub(crate) fn effective() -> Effective {
    let server = *SERVER_RULES.lock().expect("rules");
    consent::effective(choice().as_ref(), consent::os_rules(), server)
}

pub(crate) fn ui() -> ErrorReportsUi {
    let e = effective();
    let asked = Choice::load(&data_dir()).is_some_and(|c| c.asked);
    ErrorReportsUi {
        send: e.send,
        project: e.project,
        send_locked: e.send_locked,
        project_locked: e.project_locked,
        unsent: queue::unsent_count(&crash_dir()),
        ask: cfg!(any(target_os = "macos", target_os = "linux"))
            && !asked
            && !(e.send_locked && e.project_locked),
    }
}

fn refresh(app: &AppHandle) {
    let shown = ui();
    app.state::<NuviraApp>().update(app, |ui| ui.error_reports = shown);
}

/// The server's rules arrived or changed.
pub(crate) fn set_server_rules(app: &AppHandle, rules: Rules) {
    let changed = std::mem::replace(&mut *SERVER_RULES.lock().expect("rules"), rules) != rules;
    if changed {
        info!(send = rules.send.name(), project = rules.project.name(), "error reports' rules of the server");
        refresh(app);
    }
}

/// The choice kept by the agent: the service's copy (written by the setup or
/// the MSI) when the person has made none yet, or when it is the installation's
/// (`installer`: the boxes of a setup run after the person's choice); and its
/// installation ID while both send, so that the app's reports and the service's
/// are one installation. The service's data folder is readable only by
/// administrators, so it comes through the agent.
pub(crate) fn agents_choice(
    app: &AppHandle,
    send: bool,
    project: bool,
    installer: bool,
    installation: String,
) {
    let own = Choice::load(&data_dir());
    let agent = Choice { send, project: project && send, asked: true, installation, installer };
    let Some(c) = Choice::from_agent(own.as_ref(), &agent) else { return };
    let taken = own.as_ref().is_none_or(|o| o.send != c.send || o.project != c.project);
    match c.save(&data_dir()) {
        Ok(()) if taken => {
            info!(send = c.send, project = c.project, "error reports: the installation's choice taken")
        }
        Ok(()) => info!("error reports: the installation ID of the agent's choice taken"),
        Err(e) => warn!("error reports' choice not saved: {e}"),
    }
    refresh(app);
}

/// The choice for the agent (kept in its data folder: the service's copy).
pub(crate) fn send_choice(commands: &tokio::sync::mpsc::UnboundedSender<AgentCommand>) {
    if let Some(c) = choice() {
        let stored = AgentCommand::ErrorReportsChoice {
            send: c.send,
            project: c.project,
            stored: true,
            installation: String::new(),
        };
        let _ = commands.send(stored);
    }
}

/// The switches of the settings, and the answer to the first start's question.
#[tauri::command]
pub(crate) fn set_error_reports(
    app: AppHandle,
    state: State<NuviraApp>,
    send: bool,
    project: bool,
) -> Result<ErrorReportsUi, String> {
    let current = choice().unwrap_or_default();
    let new = current.with(send, project);
    new.save(&data_dir()).map_err(|e| e.to_string())?;
    info!(send = new.send, project = new.project, "error reports chosen in the app");
    // With its installation ID: the service's agent keeps the same one, so that
    // a report sent at once already has the computer's one ID.
    state.send(AgentCommand::ErrorReportsChoice {
        send: new.send,
        project: new.project,
        stored: false,
        installation: new.installation.clone(),
    });
    refresh(&app);
    if effective().send || effective().project {
        let app = app.clone();
        tauri::async_runtime::spawn(async move { send_now(&app, true).await });
    }
    Ok(ui())
}

/// "Show what is sent": the folder of the crash files.
#[tauri::command]
pub(crate) fn open_crash_folder(app: AppHandle) -> Result<(), String> {
    let dir = crash_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    app.opener().open_path(dir.display().to_string(), None::<&str>).map_err(|e| e.to_string())
}

/// "Delete unsent reports".
#[tauri::command]
pub(crate) fn delete_unsent_reports(app: AppHandle) -> usize {
    let deleted = queue::delete_unsent(&crash_dir());
    info!(deleted, "unsent error reports deleted by the person");
    refresh(&app);
    deleted
}

/// The agent registered on its server: the reports go to it (again, if they were
/// handed over before and not kept).
pub(crate) fn on_online(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { send_now(&app, true).await });
}

/// The server kept a report handed over.
pub(crate) fn stored(app: &AppHandle, id: &str) {
    let name = HANDED.lock().expect("handed").as_mut().and_then(|h| h.remove(id));
    if let Some(name) = name {
        info!(file = name, "error report kept by the server");
        queue::mark_sent(&crash_dir(), &name, queue::Leg::Server);
        refresh(app);
    }
}

/// At the start (after a while) and every 10 minutes.
pub(crate) fn start(app: &AppHandle) {
    refresh(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(15)).await;
        loop {
            send_now(&app, false).await;
            tokio::time::sleep(Duration::from_secs(10 * 60)).await;
        }
    });
}

/// Sends what may go: to the developers here, to the server through the agent.
/// `again`: also the reports already handed over in this run (a new registration).
async fn send_now(app: &AppHandle, again: bool) {
    let e = effective();
    let dir = data_dir();
    if e.project {
        let installation = choice().map(|c| c.installation).unwrap_or_default();
        nuvira_reports::send_to_project(&dir, &e, &installation).await;
    }
    if e.send {
        let state = app.state::<NuviraApp>();
        if state.commands.lock().expect("commands").is_none() {
            return;
        }
        let reports = nuvira_reports::for_server(&dir);
        let mut handed = HANDED.lock().expect("handed");
        let handed = handed.get_or_insert_with(HashMap::new);
        for (name, report) in reports {
            if !again && handed.contains_key(&report.id) {
                continue;
            }
            handed.insert(report.id.clone(), name);
            state.send(AgentCommand::SendErrorReports { reports: vec![(&report).into()] });
        }
    } else if !e.send && !HANDED.lock().expect("handed").as_ref().is_none_or(HashMap::is_empty) {
        warn!("error reports turned off: the ones handed over are left to the agent");
    }
    refresh(app);
}
