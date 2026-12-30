//! The link between the window and the agent: the service's agent reached over
//! the local channel when unattended access is installed, the events of either
//! agent turned into the interface's state, and what the person at this PC
//! allows sent to it.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nuvira_agent::{AgentCommand, AgentEvent};
use nuvira_i18n::{t, tf};
use tauri::{AppHandle, Manager};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{
    CameraRequestUi, ChatLine, ElevateRequestUi, IncomingUi, NuviraApp, SessionUi, SupportUi, SystemActionUi,
    bring_to_front, invite, load_settings, save_settings,
};

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The NuviraHub service is installed: no agent in the app, the service's one is
/// shown. If its agent does not answer (start-up, user switch) it is retried.
#[cfg(any(windows, unix))]
pub(crate) fn start_service_link(app: &AppHandle) {
    use nuvira_agent::ipc::ToApp;

    let state = app.state::<NuviraApp>();
    state.update(app, |ui| {
        ui.service = true;
        ui.status = "connecting".into();
        ui.device_id = None;
    });
    let app = app.clone();
    let handle = tauri::async_runtime::spawn(async move {
        let state = app.state::<NuviraApp>();
        let mut last_error: Option<String> = None;
        loop {
            match nuvira_agent::ipc::connect() {
                Ok((mut messages, commands)) => {
                    info!("connected to the service's agent");
                    last_error = None;
                    send_permissions(&commands);
                    *state.commands.lock().expect("commands") = Some(commands);
                    state.update(&app, |ui| {
                        ui.error = None;
                        ui.service_stopped = false;
                        ui.service_old = None;
                    });
                    while let Some(msg) = messages.recv().await {
                        match msg {
                            // With the service the server in the settings is the service's
                            // (empty = public), also for outgoing connections.
                            ToApp::Info { server, version, update_blocked, update_stale } => {
                                *state.service_server.lock().expect("service server") = Some(server.clone());
                                let moved = keep_service_server(&server);
                                state.update(&app, |ui| {
                                    ui.server = shown_server(&server);
                                    // As when the person changes the server: what the app
                                    // showed came from the old one.
                                    if moved {
                                        ui.account = None;
                                        ui.books.clear();
                                        ui.features.clear();
                                    }
                                    ui.installed = nuvira_update::newer(&version, nuvira_update::CURRENT)
                                        .then_some(version);
                                    ui.update_blocked = update_blocked;
                                    ui.update_stale = update_stale;
                                });
                                // The address book link (opened at start with the server of
                                // the settings) and its features go to the service's server.
                                if moved {
                                    crate::address_book::reopen(&app);
                                }
                            }
                            ToApp::Event { event } => on_agent_event(&app, event),
                        }
                    }
                    *state.commands.lock().expect("commands") = None;
                    warn!("link with the service's agent lost");
                    state.update(&app, |ui| {
                        ui.status = "connecting".into();
                        ui.incoming = None;
                        ui.session = None;
                        ui.camera_request = None;
                        ui.elevate_request = None;
                        ui.error = Some("@status.service_lost".into());
                    });
                }
                Err(e) => {
                    // Every 2 s while the service starts: logged once per different reason.
                    let reason = format!("{e:#}");
                    if last_error.as_ref() != Some(&reason) {
                        warn!("service agent not reachable: {reason}");
                        last_error = Some(reason);
                    }
                    // Stopped (not starting): it will not answer by itself, the
                    // interface offers to start it again.
                    let stopped = nuvira_service::service_state()
                        .is_ok_and(|s| s == nuvira_service::ServiceState::Stopped);
                    let old = if stopped {
                        nuvira_service::installed_version()
                            .filter(|v| nuvira_update::newer(nuvira_update::CURRENT, v))
                    } else {
                        None
                    };
                    state.update(&app, |ui| {
                        ui.status = if stopped { "offline" } else { "connecting" }.into();
                        ui.error = Some(
                            if stopped { "@status.service_stopped" } else { "@status.service_waiting" }
                                .into(),
                        );
                        ui.service_stopped = stopped;
                        ui.service_old = old;
                    });
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    *state.agent.lock().expect("agent") = Some(handle);
}

pub(crate) fn on_agent_event(app: &AppHandle, event: AgentEvent) {
    let state = app.state::<NuviraApp>();
    match event {
        AgentEvent::Connecting => state.update(app, |ui| ui.status = "connecting".into()),
        AgentEvent::Alias { alias, error } => state.update(app, |ui| {
            ui.alias = alias;
            ui.alias_error = error;
        }),
        AgentEvent::Online { device_id, websocket } => {
            state.update(app, |ui| {
                ui.status = "online".into();
                ui.device_id = Some(device_id);
                ui.websocket = websocket;
                ui.error = None;
            });
            invite::try_send(app);
            crate::error_reports::on_online(app);
            learn_technician_id(app);
        }
        AgentEvent::Offline { reason } => state.update(app, |ui| {
            ui.status = "offline".into();
            ui.error = (!reason.is_empty()).then_some(reason);
        }),
        AgentEvent::Password { password } => state.update(app, |ui| ui.password = password),
        AgentEvent::Incoming { session_id, viewer_id, viewer_name, support, local, no_screen } => {
            state.update(app, |ui| {
                ui.incoming = Some(IncomingUi {
                    session_id,
                    viewer_id,
                    viewer_name,
                    support,
                    local,
                    no_screen,
                    deadline_ms: now_ms() + nuvira_agent::CONFIRM_TIMEOUT.as_millis() as u64,
                })
            });
            bring_to_front(app);
        }
        AgentEvent::Support { position, taken_by, closed, error, invited_by } => state.update(app, |ui| {
            let taken = !taken_by.is_empty();
            ui.support = (!closed).then_some(SupportUi { position, taken_by, invited_by });
            if !error.is_empty() {
                ui.support_error = Some(error);
            } else if closed || taken {
                // Taken (or ended): the invitation did its part.
                ui.invite = None;
            }
        }),
        AgentEvent::IncomingClosed { session_id } => state.update(app, |ui| {
            if ui.incoming.as_ref().is_some_and(|i| i.session_id == session_id) {
                ui.incoming = None;
            }
        }),
        AgentEvent::SessionStarted { viewer_id, viewer_name, direct, terminal, no_screen, reconnected } => {
            // The technician came back by itself after a network loss: the same
            // session, said on the strip (and the chat goes on).
            let actions = match reconnected {
                true => vec![SystemActionUi { text: t("session.reconnected"), at_ms: now_ms() }],
                false => Vec::new(),
            };
            state.update(app, |ui| {
                ui.session = Some(SessionUi {
                    viewer_id,
                    viewer_name,
                    direct,
                    terminal,
                    no_screen,
                    actions,
                    elevated: false,
                    recording: false,
                    microphone: false,
                    microphone_muted: false,
                    camera: None,
                    offered: Vec::new(),
                    off: Vec::new(),
                    guests: Vec::new(),
                });
                if !reconnected {
                    ui.chat.clear();
                }
            });
            if reconnected {
                info!("the technician reconnected after a network loss");
                bring_to_front(app);
            }
        }
        AgentEvent::FileReceived { name, path } => {
            info!("file received: {path}");
            let text = tf("chat.file_received", &[("name", &name)]);
            state.update(app, |ui| ui.chat.push(ChatLine { mine: false, system: true, text }));
            bring_to_front(app);
        }
        AgentEvent::Chat { text } => {
            state.update(app, |ui| ui.chat.push(ChatLine { mine: false, system: false, text }));
            bring_to_front(app);
        }
        AgentEvent::Microphone { on } => {
            info!(on, "technician's microphone played here");
            state.update(app, |ui| {
                if let Some(session) = ui.session.as_mut() {
                    session.microphone = on;
                    if on {
                        session.microphone_muted = false;
                    }
                }
            });
        }
        AgentEvent::CameraRequest { request_id, session_id: _, viewer_id, viewer_name } => {
            info!("a technician asks to see the camera");
            state.update(app, |ui| {
                ui.camera_request = Some(CameraRequestUi {
                    request_id,
                    viewer_id,
                    viewer_name,
                    deadline_ms: now_ms() + nuvira_agent::CONFIRM_TIMEOUT.as_millis() as u64,
                })
            });
            bring_to_front(app);
        }
        AgentEvent::CameraRequestClosed { request_id } => state.update(app, |ui| {
            if ui.camera_request.as_ref().is_some_and(|r| r.request_id == request_id) {
                ui.camera_request = None;
            }
        }),
        AgentEvent::ElevateRequest { request_id, viewer_id, viewer_name } => {
            info!("a technician asks to continue as administrator");
            state.update(app, |ui| {
                ui.elevate_request = Some(ElevateRequestUi {
                    request_id,
                    viewer_id,
                    viewer_name,
                    deadline_ms: now_ms() + nuvira_agent::CONFIRM_TIMEOUT.as_millis() as u64,
                })
            });
            bring_to_front(app);
        }
        AgentEvent::ElevateRequestClosed { request_id } => state.update(app, |ui| {
            if ui.elevate_request.as_ref().is_some_and(|r| r.request_id == request_id) {
                ui.elevate_request = None;
            }
        }),
        AgentEvent::Elevated { on, error } => {
            info!(on, error, "continuing as administrator");
            let text = match on {
                true => t("session.elevated_now"),
                false => tf("session.not_elevated", &[("reason", &nuvira_i18n::message(&error))]),
            };
            let action = SystemActionUi { text, at_ms: now_ms() };
            state.update(app, |ui| {
                if let Some(session) = ui.session.as_mut() {
                    session.elevated = on;
                    session.actions.push(action);
                    let extra = session.actions.len().saturating_sub(SYSTEM_ACTIONS_KEPT);
                    session.actions.drain(..extra);
                }
            });
            // The person at the PC must see it.
            bring_to_front(app);
        }
        AgentEvent::Camera { on, viewer_name } => {
            info!(on, "camera seen by the controlling side");
            state.update(app, |ui| {
                if let Some(session) = ui.session.as_mut() {
                    session.camera = on.then(|| match viewer_name.is_empty() {
                        true => session.viewer_name.clone(),
                        false => viewer_name,
                    });
                }
            });
            // The person at the PC must see it.
            if on {
                bring_to_front(app);
            }
        }
        AgentEvent::Recording { on } => {
            info!(on, "session recorded by the controlling side");
            state.update(app, |ui| {
                if let Some(session) = ui.session.as_mut() {
                    session.recording = on;
                }
            });
            // The person at the PC must see it.
            if on {
                bring_to_front(app);
            }
        }
        AgentEvent::Permissions { offered, off } => state.update(app, |ui| {
            if let Some(session) = ui.session.as_mut() {
                session.offered = offered;
                session.off = off;
            }
        }),
        AgentEvent::SystemAction { what, name } => {
            info!(what, name, "changed with the system tools by the controlling side");
            let action = SystemActionUi { text: system_action_text(&what, &name), at_ms: now_ms() };
            state.update(app, |ui| {
                if let Some(session) = ui.session.as_mut() {
                    session.actions.push(action);
                    let extra = session.actions.len().saturating_sub(SYSTEM_ACTIONS_KEPT);
                    session.actions.drain(..extra);
                }
            });
        }
        AgentEvent::ErrorReportStored { id } => crate::error_reports::stored(app, &id),
        AgentEvent::ErrorReportsChoice { send, project, installer, installation } => {
            crate::error_reports::agents_choice(app, send, project, installer, installation)
        }
        AgentEvent::CredentialTyped { viewer_name, account, name, ok } => {
            info!(name, ok, "saved credential typed by the controlling side");
            let action =
                SystemActionUi { text: credential_text(&viewer_name, &account, &name, ok), at_ms: now_ms() };
            state.update(app, |ui| {
                if let Some(session) = ui.session.as_mut() {
                    session.actions.push(action);
                    let extra = session.actions.len().saturating_sub(SYSTEM_ACTIONS_KEPT);
                    session.actions.drain(..extra);
                }
            });
        }
        AgentEvent::Guests { names } => {
            let joined = state.ui.lock().expect("state").session.as_ref().is_some_and(|s| names.len() > s.guests.len());
            state.update(app, |ui| {
                if let Some(session) = ui.session.as_mut() {
                    session.guests = names;
                }
            });
            // The person at the PC must see who else is watching.
            if joined {
                bring_to_front(app);
            }
        }
        AgentEvent::Access { view } => state.update(app, |ui| ui.access = Some(view)),
        AgentEvent::Rules {
            recording_required,
            lock_required,
            idle_minutes,
            lan_off,
            no_tray,
            error_rules,
        } => {
            crate::tray::set_rule(app, no_tray);
            crate::error_reports::set_server_rules(app, error_rules);
            state.update(app, |ui| {
                ui.recording_required = recording_required;
                ui.lock_required = lock_required;
                ui.idle_required = idle_minutes;
                ui.lan_off = lan_off;
            })
        }
        AgentEvent::SessionEnded { error } => state.update(app, |ui| {
            ui.session = None;
            ui.camera_request = None;
            ui.elevate_request = None;
            if let Some(e) = error {
                info!("session ended: {e}");
            }
        }),
    }
}

/// Changes made with the system tools kept on the strip (the latest ones).
const SYSTEM_ACTIONS_KEPT: usize = 8;

/// What the strip says of a change made with the system tools, at the time it happened.
fn system_action_text(what: &str, name: &str) -> String {
    let key = match what {
        "process_ended" => "session.action_process_ended",
        "service_started" => "session.action_service_started",
        "service_stopped" => "session.action_service_stopped",
        "service_restarted" => "session.action_service_restarted",
        "service_start_changed" => "session.action_service_start_changed",
        _ => "session.action_other",
    };
    tf(key, &[("name", name)])
}

/// The strip's line for a saved credential (S6): who (the technician's account,
/// else the viewer's name) and the credential's name, never what was typed.
fn credential_text(viewer_name: &str, account: &str, name: &str, ok: bool) -> String {
    let who = if account.trim().is_empty() { viewer_name } else { account };
    let key = if ok { "session.action_credential" } else { "session.action_credential_stopped" };
    tf(key, &[("account", who), ("name", name)])
}

#[cfg(any(windows, unix))]
/// The app's settings take the server of the service's agent: the field shows that
/// one, so it is the one a later installation must use. Without it, unattended
/// access installed with another server (`service install --server`, the MSI, an
/// older app) moved to the app's own server, often the public one, with a new ID,
/// when the person removed it and installed it again from the app.
/// True when the settings had another server.
fn keep_service_server(server: &str) -> bool {
    let shown = shown_server(server);
    let mut settings = load_settings();
    if settings.server.trim().eq_ignore_ascii_case(&shown) {
        return false;
    }
    info!(server = %shown, "the service's server kept in the app's settings");
    settings.server = shown;
    // The fingerprint and the address book sign-in went with the old server: the new
    // one is checked on first use (as when the person changes the server).
    settings.server_key = None;
    settings.token = None;
    if let Err(e) = save_settings(&settings) {
        warn!("settings not saved: {e:#}");
    }
    true
}

/// Server as shown in the settings: empty for the public one.
fn shown_server(server: &str) -> String {
    if server.trim().eq_ignore_ascii_case(nuvira_transport::signal::PUBLIC_SERVER) {
        String::new()
    } else {
        server.trim().to_string()
    }
}

/// What the person at this PC allows, for the agent (the app's or the service's).
pub(crate) fn send_permissions(commands: &mpsc::UnboundedSender<AgentCommand>) {
    let settings = load_settings();
    let _ = commands.send(AgentCommand::AllowPrivacy { allow: !settings.no_privacy });
    let _ = commands.send(AgentCommand::AllowTerminal { allow: !settings.no_terminal });
    let _ = commands.send(AgentCommand::AllowSystemTools { allow: !settings.no_system_tools });
    let _ = commands.send(AgentCommand::AllowCamera { allow: !settings.no_camera });
    let _ = commands.send(AgentCommand::AllowTunnel { allow: !settings.no_tunnel });
    let _ = commands.send(AgentCommand::AllowPrint { allow: !settings.no_print });
    let _ = commands.send(AgentCommand::AllowRecording { allow: !settings.no_recording });
    let _ = commands.send(AgentCommand::LockOnEnd { on: settings.lock_on_end });
    let _ = commands.send(AgentCommand::IdleMinutes { minutes: settings.idle_minutes });
    let _ = commands.send(AgentCommand::LanVisible { visible: !settings.lan_hidden });
    crate::error_reports::send_choice(commands);
    // The rules of unattended access as they are now (the agent's first report may
    // be older than the last change).
    let _ = commands.send(AgentCommand::GetAccess);
}

/// Shows this app's technician ID ([`nuvira_viewer::technician_id`]) next to "Your
/// ID", for the server the app is on now; nothing when it cannot be learnt.
pub(crate) fn learn_technician_id(app: &AppHandle) {
    let state = app.state::<NuviraApp>();
    let server = state.ui.lock().expect("state").server.clone();
    let key = load_settings().server_key;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let id = match nuvira_viewer::technician_id(&server, key.as_deref()).await {
            Ok(id) => Some(id),
            Err(e) => {
                info!("technician ID not learnt: {e:#}");
                None
            }
        };
        let state = app.state::<NuviraApp>();
        // The server changed meanwhile: the next learning shows that one's.
        state.update(&app, |ui| {
            if ui.server == server {
                ui.technician_id = id;
            }
        });
    });
}

#[cfg(test)]
mod tests {
    /// The strip's line for a saved credential: the account (else the viewer's
    /// name) and the credential's name, typed or stopped.
    #[test]
    fn credential_line() {
        nuvira_i18n::init(Some("en"));
        let typed = super::credential_text("Tech PC", "Anna", "Studio admin", true);
        assert_eq!(typed, "Anna typed a saved credential (Studio admin)");
        let stopped = super::credential_text("Tech PC", " ", "Studio admin", false);
        assert!(stopped.starts_with("Tech PC ") && stopped.contains("(Studio admin)"), "{stopped}");
    }
}
