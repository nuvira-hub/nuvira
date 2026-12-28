//! NuviraHub — desktop application.
//!
//! Main window (Tauri) with the ID and password of this device, the state of the
//! connection to nuvira-server, confirmation of incoming requests and start of
//! sessions towards other devices. The agent runs in this process (the
//! `nuvira_agent` library) or, if nuvira-service is installed, it is the
//! service's and the app talks to it through the local channel (`nuvira_agent::ipc`).
//! The remote session window is `nuvira-viewer`, started as a separate process
//! (native wgpu window, decision D5).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod access_ui;
mod address_book;
mod agent_link;
mod app_update;
mod book_csv;
mod branding;
mod error_reports;
mod invite;
#[cfg(target_os = "macos")]
mod mac_links;
#[cfg(target_os = "linux")]
mod linux_links;
mod local_book;
mod outgoing;
mod queue_alert;
mod settings;
mod settings_ui;
mod tray;
mod web_links;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nuvira_agent::{AgentCommand, AgentConfig, ServerOptions};
use nuvira_codec::{EncoderChoice, EncoderPlan};
use nuvira_i18n::{t, tf};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, UserAttentionType};
use tauri_plugin_opener::OpenerExt;
use tokio::sync::mpsc;
use tracing::{info, warn};

#[cfg(any(windows, unix))]
use agent_link::start_service_link;
use agent_link::{on_agent_event, send_permissions};
use app_update::{start_auto_restart, start_update_checks, started_as, wait_for_predecessor};
use outgoing::launch_viewer;
use settings::{
    apply_branding, apply_file_config, apply_policy, file_invite, load_settings, policy_server, record_dir, save_settings,
    service_server_key,
};
use settings_ui::print_choice;

const SOURCE_URL: &str = "https://github.com/nuvira-hub/nuvira";
/// Terms of use of the public server, in the interface language: `{lang}` is replaced.
const TERMS_URL: &str = "https://nuvirahub.dev/{lang}/terms/";
/// This PC can be controlled (capture, input): on Windows, on macOS
/// (ScreenCaptureKit, Quartz events) and on Linux with a Wayland session
/// (remote desktop portal) or an X11 one (XTest).
fn controllable() -> bool {
    cfg!(windows)
        || cfg!(target_os = "macos")
        || (cfg!(target_os = "linux") && ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|v| std::env::var_os(v).is_some()))
}

/// macOS gives the screen and accepts mouse and keyboard only with two
/// permissions the person grants in System Settings. Asked at start: the system
/// shows its own dialog for Screen Recording (once), and Accessibility's page of
/// the settings is opened while it is missing.
#[cfg(target_os = "macos")]
fn mac_permissions() {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    if !unsafe { CGPreflightScreenCaptureAccess() } {
        info!("asking for the Screen Recording permission");
        unsafe { CGRequestScreenCaptureAccess() };
    }
    if !unsafe { AXIsProcessTrusted() } {
        info!("opening the Accessibility settings");
        let _ = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            .spawn();
    }
}

/// Unattended access: the system service on Windows, a user service on Linux
/// (systemd) and macOS (launchd).
const UNATTENDED: bool = cfg!(windows) || cfg!(target_os = "linux") || cfg!(target_os = "macos");

/// State shown by the interface (sent with the "state" event).
#[derive(Debug, Default, Clone, Serialize)]
struct UiState {
    server: String,
    /// "connecting", "online", "offline", "viewer_only".
    status: String,
    /// See [`controllable`].
    controllable: bool,
    /// See [`UNATTENDED`].
    unattended: bool,
    /// "windows", "linux", "macos": some texts and buttons depend on it.
    platform: String,
    device_id: Option<String>,
    /// This app's ID as the one who connects (its viewer key's, on the same server):
    /// the one computers' and the console's lists of who may connect name (A1).
    technician_id: Option<String>,
    /// This computer's alias on the server (typed instead of the ID), and why the
    /// one asked for is not it.
    alias: String,
    alias_error: String,
    websocket: bool,
    /// ID and password are the service's (unattended access).
    service: bool,
    /// Unattended access installed for the whole computer by the organisation
    /// (Linux: `nuvira service deploy`): no Install or Remove here.
    service_managed: bool,
    /// Linux and macOS: the system's part of unattended access (sign-in screen,
    /// printer) is installed, maybe left behind by a Remove whose administrator
    /// prompt was dismissed: Remove stays offered to take it away.
    system_installed: bool,
    /// The organisation's policies set the permanent password: not changed here
    /// (the service would put the policy's back).
    password_managed: bool,
    password: String,
    error: Option<String>,
    incoming: Option<IncomingUi>,
    /// A technician asks to see the camera: the person answers (remote camera).
    camera_request: Option<CameraRequestUi>,
    /// A technician asks to continue as administrator (docs/58): the person answers.
    elevate_request: Option<ElevateRequestUi>,
    session: Option<SessionUi>,
    /// Message of the last session towards another device.
    viewer_message: Option<String>,
    /// Chat with whoever is controlling this PC (current or last session).
    chat: Vec<ChatLine>,
    /// Account signed in to the server's address book.
    account: Option<address_book::AccountUi>,
    /// This computer's support request, while it is open (support queue).
    support: Option<SupportUi>,
    /// Why the last support request was refused ("@key"), e.g. an expired invitation.
    support_error: Option<String>,
    /// An invitation link received and not finished yet (invite.rs).
    invite: Option<invite::InviteUi>,
    /// A session just ended: the interface asks the technician for a note.
    note_request: Option<NoteRequestUi>,
    books: Vec<address_book::BookUi>,
    address_book_error: Option<String>,
    /// While a single sign-on waits in the browser: the ID its confirmation page
    /// names (the address book connection's own, not `device_id`).
    sso_device_id: Option<String>,
    /// Optional modules of the server (NuviraHub Pro): the interface shows their
    /// functions only when listed.
    features: Vec<String>,
    /// Newer version offered by the server (app not installed: the service updates
    /// an installed one by itself).
    update: Option<String>,
    /// Newer version installed by the service while this app was open: restart it.
    installed: Option<String>,
    /// A version the service keeps failing to install (something on the PC stops it).
    update_blocked: Option<String>,
    /// Updates look held back: the newest version the server offers is old or has
    /// no signed time (from the app's own check, or from the service's agent).
    update_stale: Option<nuvira_update::Stale>,
    /// The service is installed but stopped: this PC is not reachable.
    service_stopped: bool,
    /// Version of the stopped service's program, when older than this app (starting
    /// it again also updates it).
    service_old: Option<String>,
    /// Privacy mode allowed on this PC (settings).
    privacy_allowed: bool,
    /// Remote terminal allowed on this PC (settings).
    terminal_allowed: bool,
    /// System tools (processes, services, logs) allowed on this PC (settings).
    system_tools_allowed: bool,
    /// Technicians may ask to see the camera (settings; asked every time anyway).
    camera_allowed: bool,
    /// TCP tunnels allowed on this PC (settings).
    tunnel_allowed: bool,
    /// Remote printing allowed on this PC (settings).
    print_allowed: bool,
    /// Recordings of the sessions allowed on this PC (settings).
    recording_allowed: bool,
    /// This PC is announced on the local network (settings).
    lan_visible: bool,
    /// The server's rules never announce it: the setting is locked.
    lan_off: bool,
    /// The server's rules record every session: the setting is locked.
    recording_required: bool,
    /// This PC is locked when a session ends (settings).
    lock_on_end: bool,
    /// The server's rules lock it at the end of every session: the setting is locked.
    lock_required: bool,
    /// The rules of unattended access, as the agent tells them (no secrets).
    access: Option<nuvira_agent::access::View>,
    /// Sessions end after this many minutes without activity (settings, 0 never).
    idle_minutes: u32,
    /// The server's rules end them after this many (0: no rule).
    idle_required: u32,
    /// Sessions towards other computers are recorded from the start (settings).
    record_sessions: bool,
    /// Sessions towards other computers hide their wallpaper (settings).
    hide_wallpaper: bool,
    /// Folder of the recordings.
    record_dir: String,
    /// Documents of remote computers go to this printer without asking (chosen in the
    /// session window's print window; `print.json` of the viewer).
    print_auto: Option<String>,
    /// GNOME: the lock-screen extension is installed but not loaded in this
    /// session yet; the person must sign out and in once.
    gnome_sign_in_again: bool,
    /// The server is set by the organisation's policies: the field is read-only.
    server_managed: bool,
    /// Error reports: the switches, whether an administrator set them, the
    /// question at the first start (macOS, Linux).
    error_reports: error_reports::ErrorReportsUi,
}

/// A change made with the system tools on this PC, for the strip.
#[derive(Debug, Clone, Serialize)]
struct SystemActionUi {
    text: String,
    /// When it happened (ms since 1970).
    at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct ChatLine {
    /// Written by the person using this PC.
    mine: bool,
    /// App notice (e.g. file received), not a message.
    system: bool,
    text: String,
}

#[derive(Debug, Clone, Serialize)]
struct NoteRequestUi {
    device_id: String,
    name: String,
}

/// State of this computer's support request: its place in the queue (0 until the
/// server answers) and who took it.
#[derive(Debug, Clone, Default, Serialize)]
struct SupportUi {
    position: u32,
    taken_by: String,
    /// The technician it is for (an invitation, docs/47-invitations.md).
    invited_by: String,
}

#[derive(Debug, Clone, Serialize)]
struct IncomingUi {
    session_id: String,
    viewer_id: String,
    viewer_name: String,
    /// The technician who took this computer's support request.
    support: bool,
    /// From the local network without the server: name and ID not checked.
    local: bool,
    /// A session without the screen, with all the tools (terminal, files,
    /// processes, services, logs): the request says it.
    no_screen: bool,
    /// Request deadline (ms since 1970): the interface shows the countdown.
    deadline_ms: u64,
}

/// The question about the camera, shown like a connection request.
#[derive(Debug, Clone, Serialize)]
struct CameraRequestUi {
    request_id: String,
    viewer_id: String,
    viewer_name: String,
    /// Deadline (ms since 1970): the interface shows the countdown.
    deadline_ms: u64,
}

/// The question about continuing as administrator, then the Windows prompt.
#[derive(Debug, Clone, Serialize)]
struct ElevateRequestUi {
    request_id: String,
    viewer_id: String,
    viewer_name: String,
    /// Deadline (ms since 1970): the interface shows the countdown.
    deadline_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
struct SessionUi {
    viewer_id: String,
    viewer_name: String,
    direct: bool,
    /// Terminal only: nothing shows on the screen, the strip says it.
    terminal: bool,
    /// Without the screen, with all the tools: the strip says it.
    no_screen: bool,
    /// What the system tools changed on this PC (process ended, service started...),
    /// the latest last: the strip shows each one as it happens and keeps a few.
    actions: Vec<SystemActionUi>,
    /// The session goes on as administrator (docs/58): the strip says it.
    elevated: bool,
    /// Whoever controls this PC is recording the session: the strip says it.
    recording: bool,
    /// The technician's microphone is played here: the strip says it.
    #[serde(default)]
    microphone: bool,
    /// The person here muted it.
    #[serde(default)]
    microphone_muted: bool,
    /// The technician sees the camera (by this name): the strip says it, with Stop.
    camera: Option<String>,
    /// What the session has ("input", "clipboard", "files", "terminal", "tunnel",
    /// "print") and what the person here switched off of it, from the strip.
    offered: Vec<String>,
    off: Vec<String>,
    /// Viewers who joined the session (shared sessions): the strip names them.
    guests: Vec<String>,
}

/// Settings saved in `app.json` in the data folder.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Settings {
    server: String,
    /// Remembered address book sign-in (server token, not the password), in
    /// memory only: the file has it protected as the local address book's
    /// passwords are ([`Settings::token_protected`]).
    #[serde(skip)]
    token: Option<String>,
    /// The token protected with DPAPI on Windows, with the address book's key
    /// (the Keychain, the Secret Service) elsewhere: a copy of `app.json` alone
    /// does not sign anybody in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_protected: Option<String>,
    /// The token in clear text, as versions up to 0.28 saved it: read once and
    /// saved protected.
    #[serde(default, rename = "token", skip_serializing)]
    plain_token: Option<String>,
    /// Interface language ("auto" or a code from `nuvira_i18n::LANGUAGES`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    /// Server certificate fingerprint, when it came with the server in the file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server_key: Option<String>,
    /// The person at this PC does not allow privacy mode (black screen during sessions).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_privacy: bool,
    /// The person at this PC does not allow the remote terminal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_terminal: bool,
    /// The person at this PC does not allow the system tools (processes, services, logs).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_system_tools: bool,
    /// The person at this PC does not let technicians ask for the camera.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_camera: bool,
    /// The person at this PC does not allow TCP tunnels to its network.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_tunnel: bool,
    /// The person at this PC does not allow remote printing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_print: bool,
    /// The person at this PC does not allow recordings of the sessions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_recording: bool,
    /// This PC is not announced on the local network ("On this network").
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    lan_hidden: bool,
    /// This PC is locked when a session ends.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    lock_on_end: bool,
    /// Sessions end after this many minutes without activity (0: never).
    #[serde(default, skip_serializing_if = "is_zero")]
    idle_minutes: u32,
    /// Sessions towards other computers are recorded from the start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    record_sessions: bool,
    /// Sessions towards other computers hide their wallpaper.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hide_wallpaper: bool,
    /// Linux and macOS: the server the sign-in screen's agent was given last by this app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signin_server: Option<String>,
    /// Folder of the recordings, when not the default one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record_dir: Option<String>,
    /// The name and e-mail address the person gave in their last support request:
    /// offered again, and sent with the requests of invitation links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    support_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    support_email: Option<String>,
}

/// Installed for the whole computer by the organisation (Linux, macOS).
/// The permanent password comes from the organisation's policies.
fn password_managed() -> bool {
    #[cfg(any(windows, unix))]
    return nuvira_service::policy::read().password_hash.is_some();
    #[cfg(not(any(windows, unix)))]
    false
}

/// The service of unattended access is installed (running or not).
fn service_installed() -> bool {
    nuvira_service::service_state().is_ok_and(|s| s != nuvira_service::ServiceState::NotInstalled)
}

fn service_managed() -> bool {
    #[cfg(unix)]
    return nuvira_service::managed::installed();
    #[cfg(not(unix))]
    false
}

/// The customisation for the interface (null for the standard program).
#[tauri::command]
fn get_branding() -> Option<branding::Branding> {
    branding::get().cloned()
}

/// Opens the support site of the customisation (only that address).
#[tauri::command]
fn open_support(app: AppHandle) -> Result<(), String> {
    let url = branding::get().map(|b| b.support_url.clone()).unwrap_or_default();
    if url.is_empty() {
        return Err(t("err.unexpected"));
    }
    app.opener().open_url(&url, None::<&str>).map_err(|e| e.to_string())
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Settings {
    /// In place of a settings file that cannot be read: everything the person
    /// at this PC can switch off stays off until they choose again (the agent
    /// gets these, and the defaults would allow everything).
    fn after_a_bad_file() -> Self {
        Self {
            no_privacy: true,
            no_terminal: true,
            no_system_tools: true,
            no_camera: true,
            no_tunnel: true,
            no_print: true,
            no_recording: true,
            lan_hidden: true,
            ..Self::default()
        }
    }
}

struct NuviraApp {
    ui: Mutex<UiState>,
    password: Arc<Mutex<String>>,
    commands: Mutex<Option<mpsc::UnboundedSender<AgentCommand>>>,
    agent: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
    /// Encoder chosen at the first session (the test takes a couple of seconds).
    plan: Mutex<Option<EncoderPlan>>,
    address_book: address_book::Link,
    /// Server the service's agent is registered on (from its Info), if linked.
    service_server: Mutex<Option<String>>,
}

impl NuviraApp {
    fn update(&self, app: &AppHandle, change: impl FnOnce(&mut UiState)) {
        let state = {
            let mut ui = self.ui.lock().expect("state");
            change(&mut ui);
            ui.clone()
        };
        let _ = app.emit("state", &state);
        tray::changed(app, &state);
    }

    fn send(&self, command: AgentCommand) {
        if let Some(tx) = self.commands.lock().expect("commands").as_ref() {
            let _ = tx.send(command);
        }
    }
}

/// Brings the window to the front (incoming connection request).
fn bring_to_front(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        keep_on_screen(&window);
        let _ = window.set_focus();
        let _ = window.request_user_attention(Some(UserAttentionType::Critical));
    }
}

/// Moves (and, if needed, shrinks) a window whose edges are off the screen or under the
/// taskbar: the buttons of a question have to be in view.
fn keep_on_screen(window: &tauri::WebviewWindow) {
    if window.is_maximized().unwrap_or(true) || window.is_fullscreen().unwrap_or(true) {
        return;
    }
    let (Ok(at), Ok(outer), Ok(inner), Ok(Some(monitor))) =
        (window.outer_position(), window.outer_size(), window.inner_size(), window.current_monitor())
    else {
        return;
    };
    let area = monitor.work_area();
    // Windows counts an invisible border around the window: a snapped window seems to
    // reach a few pixels out.
    let slack = (16.0 * monitor.scale_factor()) as i32;
    let x = fit(at.x, outer.width, area.position.x, area.size.width, slack);
    let y = fit(at.y, outer.height, area.position.y, area.size.height, slack);
    if (x.1, y.1) != (outer.width, outer.height) {
        let frame = (outer.width.saturating_sub(inner.width), outer.height.saturating_sub(inner.height));
        let size = tauri::PhysicalSize::new(x.1.saturating_sub(frame.0), y.1.saturating_sub(frame.1));
        let _ = window.set_size(size);
    }
    if (x.0, y.0) != (at.x, at.y) {
        let _ = window.set_position(tauri::PhysicalPosition::new(x.0, y.0));
    }
}

/// Start and length of a window side inside an area, left alone within `slack`.
fn fit(at: i32, length: u32, from: i32, room: u32, slack: i32) -> (i32, u32) {
    let end = from + room as i32;
    if at >= from - slack && at + length as i32 <= end + slack {
        return (at, length);
    }
    let length = length.min(room);
    (at.clamp(from, end - length as i32), length)
}

/// Starts (or restarts, if the server changes) the agent in Tauri's runtime, or the
/// link with the service's agent if the service is installed.
fn start_agent(app: &AppHandle) {
    start_agent_with(app, true);
}

/// `ask`: macOS asks for its permissions (not again at every retry).
fn start_agent_with(app: &AppHandle, ask: bool) {
    let state = app.state::<NuviraApp>();
    if let Some(old) = state.agent.lock().expect("agent").take() {
        old.abort();
    }
    // Learnt again once the agent is on its server (maybe another one now).
    state.ui.lock().expect("state").technician_id = None;
    if !controllable() {
        // Only a viewer: its ID is the one to give.
        agent_link::learn_technician_id(app);
        return;
    }
    #[cfg(target_os = "macos")]
    if ask {
        mac_permissions();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = ask;
#[cfg(any(windows, unix))]
    if nuvira_agent::ipc::service_installed() {
        start_service_link(app);
        return;
    }
    let server =
        nuvira_transport::signal::server_or_public(&state.ui.lock().expect("state").server).to_string();
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    send_permissions(&commands_tx);
    *state.commands.lock().expect("commands") = Some(commands_tx);
    state.update(app, |ui| {
        ui.status = "connecting".into();
        ui.device_id = None;
        ui.error = None;
    });

    let app = app.clone();
    let handle = tauri::async_runtime::spawn(async move {
        let state = app.state::<NuviraApp>();
        let mut config = AgentConfig {
            display: None,
            synthetic: None,
            bitrate_kbps: 8000,
            fps: 60,
            plan: EncoderPlan::Software,
            fixed_bitrate: false,
            view_only: false,
        };
        let cached = *state.plan.lock().expect("encoder");
        config.plan = match cached {
            Some(plan) => plan,
            None => {
                let settings = config.encoder_settings();
                let plan = tokio::task::spawn_blocking(move || {
                    nuvira_codec::plan_encoder(EncoderChoice::Auto, settings)
                })
                .await
                .unwrap_or(EncoderPlan::Software);
                *state.plan.lock().expect("encoder") = Some(plan);
                plan
            }
        };
        let opts = ServerOptions {
            server_name: server,
            server_key: load_settings().server_key.and_then(|k| nuvira_transport::parse_fingerprint(&k).ok()),
            transport: nuvira_transport::signal::TransportMode::Auto,
            server_ws: None,
            identity_path: nuvira_transport::identity::data_dir().join("device.key"),
            confirm: true,
            permanent_password_hash: None,
            info_file: None,
            unattended: false,
            // This app shows the agent's questions.
            app: true,
        };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let pump_app = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(event) = events_rx.recv().await {
                on_agent_event(&pump_app, event);
            }
        });
        if let Err(e) =
            nuvira_agent::serve_via_server(config, opts, state.password.clone(), events_tx, commands_rx).await
        {
            warn!("agent ended: {e:#}");
            state.update(&app, |ui| {
                ui.status = "offline".into();
                ui.error = Some(format!("{e:#}"));
            });
            // Started before the network was there (after a restart: the server's
            // name not resolved yet), or the server away: tried again.
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            info!("starting the agent again");
            start_agent_with(&app, false);
        }
    });
    *state.agent.lock().expect("agent") = Some(handle);
}

#[tauri::command]
fn get_state(state: State<NuviraApp>) -> UiState {
    let mut ui = state.ui.lock().expect("state");
    // The session window changes it: read again every time.
    ui.print_auto = print_choice()
        .filter(|c| c["automatic"].as_bool() == Some(true))
        .and_then(|c| c["printer"].as_str().map(String::from));
    ui.gnome_sign_in_again = gnome_sign_in_again();
    // New crash files (a session window's) while the app is open.
    ui.error_reports = error_reports::ui();
    ui.clone()
}

/// See [`UiState::gnome_sign_in_again`]: asked to GNOME Shell at most every 30 s.
#[cfg(target_os = "linux")]
fn gnome_sign_in_again() -> bool {
    static LAST: Mutex<Option<(std::time::Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().expect("gnome");
    if let Some((at, value)) = *last
        && at.elapsed() < std::time::Duration::from_secs(30)
    {
        return value;
    }
    let value = nuvira_service::gnome::sign_in_again_needed();
    *last = Some((std::time::Instant::now(), value));
    value
}

#[cfg(not(target_os = "linux"))]
fn gnome_sign_in_again() -> bool {
    false
}

/// Saves the server. With the service installed it is the service's server: the
/// service is installed again with it (administrator prompt), keeping device key and
/// permanent password; nothing changes if the prompt is cancelled.
#[tauri::command]
async fn set_server(app: AppHandle, server: String) -> Result<Option<String>, String> {
    if branding::get().is_some_and(|b| b.lock_server) {
        return Err(t("err.locked"));
    }
    if policy_server().is_some() {
        return Err(t("err.policy"));
    }
    let server = server.trim().to_string();
    if !server.is_empty() {
        nuvira_transport::resolve_addr(&server, nuvira_transport::signal::DEFAULT_PORT)
            .map_err(|e| tf("err.invalid_address", &[("e", &e.to_string())]))?;
    }
    // Shown under the field when the server was saved but not everything followed it.
    #[allow(unused_mut)]
    let mut note: Option<String> = None;
#[cfg(any(windows, unix))]
    if nuvira_agent::ipc::service_installed() {
        let current = app.state::<NuviraApp>().service_server.lock().expect("service server").clone();
        let wanted = nuvira_transport::signal::server_or_public(&server);
        if current.as_deref().is_none_or(|s| !s.eq_ignore_ascii_case(wanted)) {
            #[cfg(windows)]
            {
                let mut params = format!("service install --server \"{server}\"");
                if let Some(key) = service_server_key(&server, None) {
                    params += &format!(" --server-key {key}");
                }
                tauri::async_runtime::spawn_blocking(move || run_service_command(params))
                    .await
                    .map_err(|e| e.to_string())??;
            }
            #[cfg(unix)]
            {
                let opts = nuvira_service::user::InstallOptions {
                    server: server.clone(),
                    server_key: service_server_key(&server, None),
                    password: None,
                };
                tauri::async_runtime::spawn_blocking(move || nuvira_service::user::install(&opts))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| format!("{e:#}"))?;
            }
            info!("service moved to {wanted}");
        }
        // The sign-in screen's agent has its own copy of the server, written as root and
        // not readable here: moved when the one it was last given is not this one (also
        // when the person declined the administrator prompt at the previous save).
        #[cfg(unix)]
        if nuvira_service::signin::installed()
            && load_settings().signin_server.as_deref().is_none_or(|s| !s.eq_ignore_ascii_case(wanted))
        {
            let server = server.clone();
            note = tauri::async_runtime::spawn_blocking(move || move_signin(&server))
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    let state = app.state::<NuviraApp>();
    let mut settings = load_settings();
    let changed = settings.server != server;
    settings.server = server.clone();
    if changed {
        // The address book sign-in applies to the server it was made on, and so does the
        // fingerprint that came with it in the file name.
        settings.token = None;
        settings.server_key = None;
    }
    save_settings(&settings).map_err(|e| e.to_string())?;
    state.update(&app, |ui| {
        ui.server = server;
        if changed {
            ui.account = None;
            ui.books.clear();
            ui.features.clear();
        }
    });
    if changed && let Ok(mut client) = state.address_book.client_slot() {
        *client = None;
    }
    start_agent(&app);
    if changed {
        address_book::restore(&app);
    }
    Ok(note)
}

/// Linux and macOS: the system's part of unattended access installed again with the
/// new server (one administrator prompt), so that the sign-in screen is reached on
/// the same server as the desktop. A note for the person when it did not happen.
#[cfg(unix)]
fn move_signin(server: &str) -> Option<String> {
    match nuvira_service::system::run_as_admin(false, &t("install.signin_server_reason"), server, None) {
        Ok(true) => {
            info!("sign-in screen moved to {}", nuvira_transport::signal::server_or_public(server));
            remember_signin_server(server);
            None
        }
        Ok(false) => Some(t("install.signin_server_cancelled")),
        Err(e) => {
            warn!("sign-in screen not moved to the new server: {e:#}");
            Some(tf("install.signin_server_failed", &[("e", &format!("{e:#}"))]))
        }
    }
}

/// The server the sign-in screen's agent was given last (see `set_server`).
#[cfg(unix)]
fn remember_signin_server(server: &str) {
    let mut settings = load_settings();
    settings.signin_server = Some(nuvira_transport::signal::server_or_public(server).to_string());
    if let Err(e) = save_settings(&settings) {
        warn!("settings not saved: {e:#}");
    }
}

/// The person at this PC mutes the technician's microphone, or not (this session).
#[tauri::command]
fn mute_microphone(app: AppHandle, state: State<NuviraApp>, muted: bool) {
    state.send(AgentCommand::MuteMicrophone { muted });
    state.update(&app, |ui| {
        if let Some(session) = ui.session.as_mut() {
            session.microphone_muted = muted;
        }
    });
}

#[tauri::command]
fn respond(state: State<NuviraApp>, session_id: String, accept: bool) {
    state.send(AgentCommand::Respond { session_id, accept });
}

/// The person's answer to a technician asking to see the camera.
#[tauri::command]
fn respond_camera(app: AppHandle, state: State<NuviraApp>, request_id: String, accept: bool) {
    info!(accept, "camera question answered");
    state.send(AgentCommand::RespondCamera { request_id: request_id.clone(), accept, no_app: false });
    state.update(&app, |ui| {
        if ui.camera_request.as_ref().is_some_and(|r| r.request_id == request_id) {
            ui.camera_request = None;
        }
    });
}

/// The person's answer to a technician asking to continue as administrator: with a
/// yes Windows asks its own question next.
#[tauri::command]
fn respond_elevate(app: AppHandle, state: State<NuviraApp>, request_id: String, accept: bool) {
    info!(accept, "continuing as administrator: question answered");
    state.send(AgentCommand::RespondElevate { request_id: request_id.clone(), accept });
    state.update(&app, |ui| {
        if ui.elevate_request.as_ref().is_some_and(|r| r.request_id == request_id) {
            ui.elevate_request = None;
        }
    });
}

#[tauri::command]
fn send_chat(app: AppHandle, state: State<NuviraApp>, text: String) {
    let text = text.trim().to_string();
    if text.is_empty() || state.ui.lock().expect("state").session.is_none() {
        return;
    }
    state.send(AgentCommand::Chat { text: text.clone() });
    state.update(&app, |ui| ui.chat.push(ChatLine { mine: true, system: false, text }));
}

#[tauri::command]
fn end_session(state: State<NuviraApp>) {
    state.send(AgentCommand::EndSession);
}

/// Switches something off (or back on) for the session in progress, from the strip.
#[tauri::command]
fn switch_permission(state: State<NuviraApp>, name: String, on: bool) {
    info!(name, on, "switched from the strip");
    state.send(AgentCommand::Switch { name, on });
}

/// Asks the server's team for support (support queue, NuviraHub Pro).
#[tauri::command]
fn request_support(
    app: AppHandle,
    state: State<NuviraApp>,
    message: String,
    invite: Option<String>,
    user_name: Option<String>,
    user_email: Option<String>,
) -> Result<(), String> {
    // An invitation's code typed by the person (docs/47-invitations.md).
    let invite = invite.map(|c| invite::normalize(&c)).unwrap_or_default();
    if !invite.is_empty() && !invite::valid_code(&invite) {
        return Err(t("support.invite_code_bad"));
    }
    // Who asks, optional: remembered on this computer for the next request and
    // for the requests of invitation links.
    let (user_name, user_email) =
        settings::check_contact(user_name.as_deref().unwrap_or(""), user_email.as_deref().unwrap_or(""))
            .map_err(t)?;
    settings::remember_contact(&user_name, &user_email);
    let commands = state.commands.lock().expect("commands").clone();
    let commands = commands.ok_or_else(|| t("support.not_online"))?;
    commands
        .send(AgentCommand::RequestSupport { message, invite, user_name, user_email })
        .map_err(|_| t("support.not_online"))?;
    state.update(&app, |ui| {
        ui.support = Some(SupportUi::default());
        ui.support_error = None;
    });
    Ok(())
}

/// The name and e-mail address given last time, to fill the "Ask for support" card.
#[derive(Serialize)]
struct SupportContact {
    name: String,
    email: String,
}

#[tauri::command]
fn support_contact() -> SupportContact {
    let (name, email) = settings::saved_contact();
    SupportContact { name, email }
}

/// The technician's attention for a request made for them (the taskbar flashes,
/// the dock bounces), without taking the focus.
#[tauri::command]
fn request_attention(app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.request_user_attention(Some(UserAttentionType::Informational));
    }
}

#[tauri::command]
fn cancel_support(app: AppHandle, state: State<NuviraApp>) {
    if let Some(commands) = state.commands.lock().expect("commands").as_ref() {
        let _ = commands.send(AgentCommand::CancelSupport);
    }
    state.update(&app, |ui| ui.support = None);
}

#[tauri::command]
fn open_source(app: AppHandle) -> Result<(), String> {
    app.opener().open_url(SOURCE_URL, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_terms(app: AppHandle) -> Result<(), String> {
    let url = TERMS_URL.replace("{lang}", nuvira_i18n::lang());
    app.opener().open_url(&url, None::<&str>).map_err(|e| e.to_string())
}

/// Windows: the window is a WebView2. Without the runtime Tauri stops with WebView2's
/// own error, which does not say what to install: ask, install it (for this person,
/// no administrator needed; see nuvira_service::webview2) and go on, or explain.
#[cfg(windows)]
fn ensure_webview2() {
    use nuvira_service::webview2;
    use windows::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_ICONERROR, MB_ICONQUESTION, MB_YESNO, MESSAGEBOX_STYLE, MessageBoxW,
    };
    use windows::core::HSTRING;

    if webview2::installed().is_some() {
        return;
    }
    let ask = |text: String, style: MESSAGEBOX_STYLE| {
        // SAFETY: modal message box without an owner window.
        unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from("NuviraHub"), style) }
    };
    tracing::warn!("Microsoft Edge WebView2 Runtime missing");
    if ask(nuvira_i18n::t("app.webview2_missing"), MB_YESNO | MB_ICONQUESTION) != IDYES {
        std::process::exit(1);
    }
    if let Err(e) = webview2::ensure(&std::env::temp_dir(), &|line| tracing::info!("{line}")) {
        tracing::error!("WebView2 Runtime: {e:#}");
        let text = nuvira_i18n::tf(
            "app.webview2_failed",
            &[("e", &format!("{e:#}")), ("url", webview2::DOWNLOAD_PAGE)],
        );
        ask(text, MB_ICONERROR);
        std::process::exit(1);
    }
}

fn init_logging() {
    let dir = nuvira_transport::identity::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("nuvira-app.log"));
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,wgpu=warn,zbus=error".into());
    match file {
        Ok(file) => tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .with_env_filter(filter)
            .init(),
        Err(_) => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
}

/// The other programs contained in the app, started as `nuvira.exe <name> ...`:
/// one file to download, copy and sign instead of four.
const SUBCOMMANDS: [&str; 4] = ["agent", "viewer", "service", "access"];

/// Switch sides, at the technician's: this computer's screen served by the agent's
/// code on the endpoint the viewer opened inside the session (screen, keyboard
/// and mouse only: `nuvira_agent::serve_reverse`).
fn reverse_host(
    endpoint: nuvira_transport::Endpoint,
    password: String,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>> {
    Box::pin(async move {
        let mut config = AgentConfig {
            display: None,
            synthetic: None,
            bitrate_kbps: 8000,
            fps: 30,
            plan: EncoderPlan::Software,
            fixed_bitrate: false,
            view_only: false,
        };
        let settings = config.encoder_settings();
        config.plan = tokio::task::spawn_blocking(move || {
            nuvira_codec::plan_encoder(nuvira_codec::EncoderChoice::Auto, settings)
        })
        .await
        .unwrap_or(EncoderPlan::Software);
        nuvira_agent::serve_reverse(endpoint, config, nuvira_agent::Reverse { password }).await
    })
}

/// Where a panic's crash file goes: the program's data folder, or, for a part
/// running as root on Linux and macOS without one set (the managed daemon started
/// by launchd or systemd has no home: its crash file was "not written in
/// ./nuvira/crashes: Read-only file system", rented Mac 2026-12-05), the system's
/// NuviraHub folder.
fn crash_data_dir() -> std::path::PathBuf {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // SAFETY: geteuid has no preconditions.
    if std::env::var_os("NUVIRA_DATA_DIR").is_none() && unsafe { libc::geteuid() } == 0 {
        return nuvira_service::system_data_dir();
    }
    nuvira_transport::identity::data_dir()
}

/// Writes to the standard output, ignoring a closed pipe (`nuvira --version | head -c1`):
/// `println!` panics there, and the panic left a crash report (MSI Ubuntu, 2026-12-15).
fn print_out(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// As [`print_out`], for the error output: `eprintln!` panics when nobody reads it
/// any more (`nuvira service ... 2>&1 | head -1`, a closed SSH session).
fn print_err(text: &str) {
    use std::io::Write;
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}

fn main() {
    // A panic leaves a crash file next to the logs (a viewer started by the app
    // has nobody reading its standard error). As a service, `NUVIRA_DATA_DIR` is
    // set to its data folder (ProgramData on Windows) before it does anything
    // else, and the agents it starts inherit it: the folder is asked for at the
    // time of the panic.
    let component = std::env::args()
        .nth(1)
        .and_then(|a| SUBCOMMANDS.into_iter().find(|s| *s == a))
        .unwrap_or("app");
    // The agent (its own process, or the app's own one without the service): the
    // allocator's thresholds before any thread (Linux; see the function).
    if matches!(component, "agent" | "app") {
        nuvira_agent::fixed_allocator_thresholds();
    }
    // Windows, "Continue as administrator": no crash file, the folder would be one
    // the person's programs choose for a program that runs as administrator.
    #[cfg(windows)]
    let crash_files =
        component != "service" || !nuvira_service::prepare_temporary(std::env::args().nth(2).as_deref());
    #[cfg(not(windows))]
    let crash_files = true;
    if crash_files {
        nuvira_crashlog::install(component, env!("CARGO_PKG_VERSION"), crash_data_dir);
    }
    // Error reports: the computer's policies decide above the person, for every
    // program inside this one (app, agent, service).
    nuvira_reports::consent::set_os_rules(|| nuvira_service::policy::read().error_rules());
    // This program is both: the agent can open a viewer (switch sides), the viewer
    // can serve this computer's screen.
    nuvira_agent::reverse::set_viewer_available();
    let _ = nuvira_viewer::REVERSE_HOST.set(reverse_host);
    // macOS: the black screens of privacy mode are this program started again.
    nuvira_input::privacy::overlay_if_asked();
    // macOS: the wallpaper's helper (see nuvira_capture::wallpaper).
    nuvira_capture::wallpaper::helper_if_asked();
    // macOS: the window of the technician's drawings (see nuvira_annotate).
    nuvira_annotate::helper_if_asked();
    // Before anything can replace the file (an update).
    started_as();
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    #[cfg(target_os = "macos")]
    mac_keyboard_from_policy(args.get(1).and_then(|a| a.to_str()));
    if let Some(sub) = args.get(1).and_then(|a| a.to_str()).filter(|a| SUBCOMMANDS.contains(a)) {
        // macOS: a person's agent takes the links Launch Services sends it (see
        // mac_links); not root's (no window server to talk to at the sign-in screen).
        #[cfg(target_os = "macos")]
        if sub == "agent" && unsafe { libc::getuid() } != 0 {
            let rest = args[2..].to_vec();
            mac_links::agent_with_links(move || run_subcommand("agent", &rest));
        }
        std::process::exit(run_subcommand(sub, &args[2..]));
    }
    // As the subcommands: the version, without opening the window (a script asking
    // for it would otherwise wait for the app to be closed).
    if matches!(args.get(1).and_then(|a| a.to_str()), Some("--version" | "-V")) {
        print_out(&format!("nuvira {}\n", env!("CARGO_PKG_VERSION")));
        return;
    }
    // The help too: `nuvira --help` opened the app's window (Fedora, 2026-12-14).
    if matches!(args.get(1).and_then(|a| a.to_str()), Some("--help" | "-h" | "help")) {
        print_out(&format!(
            "NuviraHub {}: remote desktop and remote support\n\n\
             Usage: nuvira [SUBCOMMAND] [OPTIONS]\n\n\
             Without a subcommand: the app's window.\n\
             \x20 agent     makes this computer controllable (command line)\n\
             \x20 viewer    controls another computer\n\
             \x20 service   unattended access and the system's parts\n\
             \x20 access    the rules of unattended access\n\n\
             `nuvira SUBCOMMAND --help` lists its options.\n",
            env!("CARGO_PKG_VERSION")
        ));
        return;
    }
    init_logging();
    // The start at login is for installations with the service (unattended access).
    if tray::hidden_start() && !service_installed() {
        info!("started hidden without the service installed: not opening");
        return;
    }
    wait_for_predecessor();
    nuvira_input::set_dpi_awareness();
    let mut settings = load_settings();
    apply_file_config(&mut settings);
    apply_branding(&mut settings);
    apply_policy(&mut settings);
    // An update of the app may have removed unattended access's LaunchAgent (`brew
    // upgrade`): put back before the app decides whether to run its own agent.
    #[cfg(target_os = "macos")]
    {
        let opts = nuvira_service::user::InstallOptions {
            server: settings.server.clone(),
            server_key: service_server_key(&settings.server, settings.server_key.as_deref()),
            password: None,
        };
        match nuvira_service::user::heal(&opts) {
            Ok(nuvira_service::user::Heal::Repaired) => info!("unattended access put back"),
            Ok(nuvira_service::user::Heal::NotNeeded(_)) => {}
            Err(e) => warn!("unattended access not put back: {e:#}"),
        }
    }
    nuvira_i18n::init(settings.language.as_deref());
    #[cfg(windows)]
    ensure_webview2();
    let password = nuvira_agent::random_password();
    let recordings = record_dir(&settings).display().to_string();
    let state = NuviraApp {
        ui: Mutex::new(UiState {
            server: settings.server,
            status: if controllable() { "connecting" } else { "viewer_only" }.into(),
            controllable: controllable(),
            unattended: UNATTENDED,
            platform: std::env::consts::OS.into(),
            password: password.clone(),
            privacy_allowed: !settings.no_privacy,
            terminal_allowed: !settings.no_terminal,
            system_tools_allowed: !settings.no_system_tools,
            camera_allowed: !settings.no_camera,
            tunnel_allowed: !settings.no_tunnel,
            print_allowed: !settings.no_print,
            recording_allowed: !settings.no_recording,
            lan_visible: !settings.lan_hidden,
            lock_on_end: settings.lock_on_end,
            idle_minutes: settings.idle_minutes,
            record_sessions: settings.record_sessions,
            hide_wallpaper: settings.hide_wallpaper,
            record_dir: recordings,
            server_managed: policy_server().is_some(),
            service_managed: service_managed(),
            system_installed: system_installed(),
            password_managed: password_managed(),
            ..Default::default()
        }),
        password: Arc::new(Mutex::new(password)),
        commands: Mutex::new(None),
        agent: Mutex::new(None),
        plan: Mutex::new(None),
        address_book: Default::default(),
        service_server: Mutex::new(None),
    };

    let started_invite = std::env::current_exe().ok().and_then(|p| file_invite(&p.to_string_lossy()));
    let mut builder = tauri::Builder::default();
    // An app started for a test next to an installed one (see
    // `nuvira_agent::ipc::test_pipe`) leaves it its single instance, its links and
    // its window's place.
    let testing = test_instance();
    if !testing {
        // One app at a time: another start (a nuvirahub:// link opened in the
        // browser) hands its link to this one and closes. First of the plugins.
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // The start at login finds the app already open: left as it is.
            if !argv.iter().any(|a| a == tray::HIDDEN_ARG) {
                bring_to_front(app);
            }
            // The program of an invitation's page started while this one runs.
            if let Some((code, server)) = argv.first().and_then(|exe| file_invite(exe)) {
                invite::receive(app, code, server);
            }
            // macOS: a link in the arguments (the agent starting the app with it);
            // Windows and Linux get it through the deep-link plugin.
            #[cfg(target_os = "macos")]
            for url in argv.iter().skip(1).filter(|a| a.starts_with("nuvirahub:")) {
                invite::open_url(app, url);
            }
        }));
    }
    builder = builder.plugin(tauri_plugin_deep_link::init()).plugin(tauri_plugin_opener::init());
    if !testing {
        // The window comes back with the size, position and maximized state it
        // had when the app last closed (a position off every connected screen is
        // not restored). Not its visibility: how the app starts decides that.
        builder = builder.plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::SIZE
                        | tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::MAXIMIZED,
                )
                .build(),
        );
    }
    builder
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            get_state,
            settings_ui::key_protection,
            set_server,
            settings_ui::new_password,
            settings_ui::set_privacy_allowed,
            settings_ui::set_recording_allowed,
            settings_ui::set_lock_on_end,
            settings_ui::set_idle_minutes,
            mute_microphone,
            settings_ui::set_alias,
            access_ui::access_totp_new,
            access_ui::access_totp_check,
            access_ui::access_save,
            settings_ui::set_record_sessions,
            settings_ui::set_hide_wallpaper,
            settings_ui::choose_record_dir,
            settings_ui::open_record_dir,
            settings_ui::set_terminal_allowed,
            settings_ui::set_system_tools_allowed,
            settings_ui::set_camera_allowed,
            settings_ui::set_tunnel_allowed,
            settings_ui::set_lan_visible,
            settings_ui::lan_computers,
            settings_ui::set_print_allowed,
            settings_ui::print_ask_again,
            respond,
            respond_camera,
            respond_elevate,
            send_chat,
            outgoing::connect_entry,
            install_service,
            repair_service,
            request_support,
            support_contact,
            cancel_support,
            request_attention,
            invite::accept_invite,
            invite::dismiss_invite,
            invite::take_queue_link,
            address_book::invite_create,
            address_book::invites_list,
            address_book::invite_delete,
            outgoing::session_note,
            address_book::support_queue,
            address_book::device_inventory,
            address_book::wake_device,
            address_book::support_take,
            address_book::notify_get,
            address_book::notify_save,
            address_book::notify_telegram_link,
            address_book::notify_test,
            uninstall_service,
            app_update::apply_update,
            app_update::restart_app,
            address_book::address_book_login,
            address_book::address_book_logout,
            address_book::address_book_refresh,
            address_book::address_book_save_entry,
            address_book::address_book_import,
            address_book::address_book_export,
            address_book::address_book_delete_entry,
            address_book::address_book_change_password,
            address_book::address_book_accounts,
            address_book::address_book_save_account,
            address_book::address_book_delete_account,
            address_book::address_book_save_book,
            address_book::address_book_delete_book,
            address_book::address_book_sso_login,
            address_book::address_book_two_factor_setup,
            address_book::address_book_two_factor_enable,
            address_book::address_book_two_factor_disable,
            address_book::address_book_two_factor_reset,
            address_book::address_book_policy,
            address_book::address_book_save_policy,
            address_book::address_book_anonymous_limits,
            address_book::address_book_save_anonymous_limits,
            end_session,
            switch_permission,
            outgoing::connect,
            open_source,
            open_terms,
            get_branding,
            open_support,
            settings_ui::i18n,
            settings_ui::set_language,
            tray::tray_hide,
            tray::tray_notice,
            error_reports::set_error_reports,
            error_reports::open_crash_folder,
            error_reports::delete_unsent_reports
        ])
        .setup(move |app| {
            if let Some(b) = branding::get().filter(|b| !b.name.is_empty())
                && let Some(window) = app.get_webview_window("main")
            {
                let _ = window.set_title(&b.name);
            }
            tray::init(app.handle());
            queue_alert::start(app.handle());
            start_update_checks(app.handle());
            start_auto_restart(app.handle());
            error_reports::start(app.handle());
            start_agent(app.handle());
            start_links(app.handle(), started_invite.clone());
            address_book::restore(app.handle());
            address_book::start_presence(app.handle());
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("starting the application")
        .run(|app, event| {
            // macOS: the Dock icon, Finder, Spotlight or `open -a` while the app
            // runs with its window hidden (started at login, or closed to the menu
            // bar) bring the window back, as the menu bar item's "Open" does; with
            // the item hidden by the organisation (NoTray) it was the only way.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { has_visible_windows: false, .. } = event {
                tracing::info!("opened again from macOS (Dock, Finder, open): the window comes back");
                tray::show_main(app);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
    // Leaves time for the agent's connections to close.
    std::thread::sleep(Duration::from_millis(100));
}

/// An app started for a test next to an installed one (Windows,
/// `NUVIRA_TEST_PIPE`, see `nuvira_agent::ipc::test_pipe`).
fn test_instance() -> bool {
    #[cfg(windows)]
    return nuvira_agent::ipc::test_pipe().is_some();
    #[cfg(not(windows))]
    false
}

/// nuvirahub:// links (invitations): this program is the scheme's handler (Windows:
/// in the user's registry; Linux: a hidden .desktop file; macOS: the app's
/// Info.plist), the link it was started with, the ones handed by later starts, and
/// the invitation in the file name.
fn start_links(app: &AppHandle, file_invite: Option<(String, String)>) {
    use tauri_plugin_deep_link::DeepLinkExt;
    #[cfg(windows)]
    if test_instance() {
        tracing::info!("test instance: nuvirahub:// links left to the installed app");
    } else if let Err(e) = app.deep_link().register_all() {
        tracing::warn!("nuvirahub:// links not registered: {e}");
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = linux_links::register() {
        tracing::warn!("nuvirahub:// links not registered: {e}");
    }
    if let Ok(Some(urls)) = app.deep_link().get_current() {
        for url in urls {
            invite::open_url(app, url.as_str());
        }
    }
    #[cfg(target_os = "macos")]
    for url in std::env::args().skip(1).filter(|a| a.starts_with("nuvirahub:")) {
        invite::open_url(app, &url);
    }
    let handle = app.clone();
    app.deep_link().on_open_url(move |event| {
        for url in event.urls() {
            invite::open_url(&handle, url.as_str());
        }
    });
    if let Some((code, server)) = file_invite {
        invite::receive(app, code, server);
    }
}

/// The app has no console of its own: from a command prompt its output must go to
/// that prompt's console. Windows does not hand a windowed program the console's
/// handles, even after attaching, so they are opened here. Output already redirected
/// (the app reading its viewer, the service's agent log) is left alone.
#[cfg(windows)]
fn attach_console() {
    use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows::core::w;

    let redirected = |which| unsafe { GetStdHandle(which) }.is_ok_and(|h| !h.is_invalid() && !h.0.is_null());
    if redirected(STD_OUTPUT_HANDLE) || unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_err() {
        return;
    }
    let Ok(console) = (unsafe {
        CreateFileW(
            w!("CONOUT$"),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )
    }) else {
        return;
    };
    for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        if !redirected(which) {
            let _ = unsafe { SetStdHandle(which, console) };
        }
    }
}

/// Installs NuviraHub on this PC for unattended access: `nuvira service install`
/// started as administrator (UAC prompt). The password travels in a temporary file,
/// not on the command line, and the outcome comes back the same way. Returns the
/// message to show, with the permanent password if it was generated.
///
/// With `change` it is already installed and only the permanent password changes:
/// installed again with the same server, so the ID stays (on Linux and macOS the
/// system's part takes the new password's hash too).
#[tauri::command]
async fn install_service(app: AppHandle, password: String, change: Option<bool>) -> Result<String, String> {
    let change = change.unwrap_or(false);
    if change && password.chars().count() < 8 {
        return Err(t("settings.install_pw_short"));
    }
    if change && password_managed() {
        return Err(t("settings.pw_managed"));
    }
    // Quick support runs and goes: it does not install.
    if branding::get().is_some_and(branding::Branding::quick) {
        return Err(t("err.locked"));
    }
    if service_managed() {
        return Err(t("install.managed"));
    }
    #[cfg(unix)]
    {
        let settings = load_settings();
        let result = tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
            // On Wayland the screen needs the person's permission: asked now, while
            // they are here, and kept for the service.
            nuvira_service::user::ask_screen_permission().map_err(|e| nuvira_i18n::message(&format!("{e:#}")))?;
            nuvira_service::user::ask_folder_access();
            let server_key = service_server_key(&settings.server, settings.server_key.as_deref());
            let opts = nuvira_service::user::InstallOptions {
                server: settings.server,
                server_key,
                password: (!password.is_empty()).then_some(password),
            };
            let generated = nuvira_service::user::install(&opts).map_err(|e| format!("{e:#}"))?;
            Ok(match generated {
                Some(generated) => tf("install.done_password", &[("password", &generated)]),
                None if change => t("settings.pw_changed"),
                None => t("install.done"),
            })
        })
        .await
        .map_err(|e| e.to_string())?;
        // macOS opened System Settings at Screen Recording but cannot bring it in
        // front of this window (apps no longer activate others): out of the way.
        #[cfg(target_os = "macos")]
        if result.as_ref().is_err_and(|e| *e == t("install.screen_permission_mac")) {
            let _ = app.hide();
        }
        // The service's agent is running with the same ID: the app's own stops now,
        // not after the printer's administrator prompt (meanwhile the two would take
        // the registration on the server from each other).
        if result.is_ok() {
            start_agent(&app);
        }
        let done = result?;
        let settings = load_settings();
        // Changing the password: the sign-in screen keeps a copy of the old one until
        // the system's part is brought up to date.
        let signin_before = change && nuvira_service::system::installed();
        let key = service_server_key(&settings.server, settings.server_key.as_deref());
        let note = tauri::async_runtime::spawn_blocking(move || install_system(&settings.server, key.as_deref()))
            .await
            .ok()
            .flatten();
        // Not brought up to date (no administrator password, or an error): said plainly.
        let hid_note = t("install.hid_allow_mac");
        let note = note.map(|n| if signin_before && n != hid_note { t("settings.pw_signin_old") } else { n });
        let left = system_installed();
        app.state::<NuviraApp>().update(&app, |ui| ui.system_installed = left);
        Ok(match note {
            Some(note) => format!("{done} {note}"),
            None => done,
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (app, password, change);
        Err(t("install.windows_only"))
    }
    #[cfg(windows)]
    {
        let settings = load_settings();
        let result = tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
            let tag = nuvira_agent::random_password();
            let password_file = std::env::temp_dir().join(format!("nuvira-{tag}.pw"));
            let mut params = format!("service install --server \"{}\"", settings.server);
            if let Some(key) = service_server_key(&settings.server, settings.server_key.as_deref()) {
                params += &format!(" --server-key {key}");
            }
            if !password.is_empty() {
                std::fs::write(&password_file, &password).map_err(|e| e.to_string())?;
                params += &format!(" --password-file \"{}\"", password_file.display());
            }
            let report = run_service_command(params);
            let _ = std::fs::remove_file(&password_file);
            let report = report?;
            // Present only if the installation generated it.
            Ok(match report["password"].as_str() {
                Some(generated) => tf("install.done_password", &[("password", generated)]),
                None if change => t("settings.pw_changed"),
                None => t("install.done"),
            })
        })
        .await
        .map_err(|e| e.to_string())?;
        // Installed: from now on the ID and passwords are the service's.
        if result.is_ok() {
            start_agent(&app);
        }
        result
    }
}

/// The system's part of unattended access, on Linux and macOS: the NuviraHub printer
/// (remote printing) and, on macOS, the sign-in screen's agent. They need root, so
/// the system asks for the administrator password once; without it the rest works
/// the same. Returns a note for the person when it was not installed.
#[cfg(unix)]
fn install_system(server: &str, server_key: Option<&str>) -> Option<String> {
    use nuvira_service::system;
    if !system::wanted() {
        return None;
    }
    match system::run_as_admin(false, &t("install.printer_reason"), server, server_key) {
        Ok(true) => {
            info!("system part of unattended access installed");
            remember_signin_server(server);
            // macOS: the virtual keyboard for the lock screen is a driver extension,
            // which the person allows once in System Settings (the page is opened).
            #[cfg(target_os = "macos")]
            match nuvira_service::hid::activate() {
                Ok(true) => {}
                Ok(false) => return Some(t("install.hid_allow_mac")),
                Err(e) => warn!("lock screen keyboard not activated: {e:#}"),
            }
            None
        }
        Ok(false) => Some(t("install.no_printer_cancelled")),
        Err(e) => {
            warn!("NuviraHub printer not installed: {e:#}");
            Some(tf("install.no_printer", &[("e", &format!("{e:#}"))]))
        }
    }
}

/// Starts the stopped service again (UAC prompt), first installing this program if the
/// installed one is older: see `nuvira service repair`. The link with the service picks
/// it up by itself.
#[tauri::command]
async fn repair_service() -> Result<(), String> {
    #[cfg(unix)]
    {
        tauri::async_runtime::spawn_blocking(nuvira_service::user::start)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:#}"))
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(t("install.windows_only"))
    }
    #[cfg(windows)]
    {
        info!("starting the stopped service again");
        tauri::async_runtime::spawn_blocking(|| run_service_command("service repair".into()))
            .await
            .map_err(|e| e.to_string())?
            .map(|_| ())
            .map_err(|e| {
                if e == t("install.cancelled") {
                    t("service.cancelled")
                } else {
                    tf("service.failed", &[("e", &e)])
                }
            })
    }
}

/// See [`UiState::system_installed`].
fn system_installed() -> bool {
    #[cfg(unix)]
    return nuvira_service::system::installed();
    #[cfg(not(unix))]
    false
}

/// Removes the user service (Linux and macOS; on Windows NuviraHub is removed
/// from the installed apps of the system settings). The app runs its own agent again.
#[tauri::command]
async fn uninstall_service(app: AppHandle) -> Result<String, String> {
    if service_managed() {
        return Err(t("install.managed"));
    }
    #[cfg(unix)]
    {
        let removed = tauri::async_runtime::spawn_blocking(|| {
            nuvira_service::user::uninstall()?;
            // Installed with unattended access, removed with it (the .deb and .rpm
            // packages keep their printer until they are removed).
            use nuvira_service::system;
            if system::installed() {
                #[cfg(target_os = "macos")]
                nuvira_service::hid::deactivate();
                match system::run_as_admin(true, &t("install.printer_remove_reason"), "", None) {
                    Ok(true) => info!("system part of unattended access removed"),
                    Ok(false) => info!("system part kept: administrator prompt declined"),
                    Err(e) => warn!("system part not removed: {e:#}"),
                }
            }
            anyhow::Ok(system::installed())
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"));
        let kept = match removed {
            Ok(kept) => kept,
            Err(e) => {
                // The user service may be gone while its removal failed later on.
                let left = system_installed();
                app.state::<NuviraApp>().update(&app, |ui| ui.system_installed = left);
                return Err(e);
            }
        };
        app.state::<NuviraApp>().update(&app, |ui| {
            ui.service = false;
            ui.service_stopped = false;
            ui.system_installed = kept;
        });
        start_agent(&app);
        // Shown as a warning: the person presses Remove again to finish.
        if kept { Err(t("install.removed_system_kept")) } else { Ok(t("install.removed")) }
    }
    #[cfg(not(unix))]
    {
        let _ = app;
        Err(t("install.windows_only"))
    }
}

/// Runs `nuvira service ...` with `params` as administrator (UAC prompt) and returns
/// its report; the outcome comes back in a temporary file.
#[cfg(windows)]
fn run_service_command(mut params: String) -> Result<serde_json::Value, String> {
    let tag = nuvira_agent::random_password();
    let report = std::env::temp_dir().join(format!("nuvira-{tag}.json"));
    params += &format!(" --report \"{}\"", report.display());
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let outcome = nuvira_service::run_elevated(&exe, &params);
    let text = std::fs::read_to_string(&report);
    let _ = std::fs::remove_file(&report);
    match outcome {
        Ok(None) => return Err(t("install.cancelled")),
        Err(e) => return Err(format!("{e:#}")),
        Ok(Some(_)) => {}
    }
    let report: serde_json::Value =
        text.ok().and_then(|t| serde_json::from_str(&t).ok()).ok_or_else(|| t("install.no_report"))?;
    if report["ok"] != true {
        return Err(report["error"].as_str().unwrap_or_default().to_string());
    }
    Ok(report)
}

/// macOS: the kind of keyboard the organisation set for the whole Mac (the
/// `Keyboard` key of the managed preferences, module `policy`) wins over
/// `NUVIRA_MAC_KEYBOARD`, for every agent: the app's own, the person's
/// installation (their LaunchAgent), the managed one and the sign-in screen's.
/// Read once at start: a change counts from the agent's next start.
#[cfg(target_os = "macos")]
fn mac_keyboard_from_policy(sub: Option<&str>) {
    if matches!(sub, Some("viewer" | "service")) {
        return;
    }
    if let Some(keyboard) = nuvira_service::policy::read().keyboard {
        // SAFETY: at the very start of main, before any other thread exists.
        unsafe { std::env::set_var("NUVIRA_MAC_KEYBOARD", keyboard) };
    }
}

fn run_subcommand(sub: &str, rest: &[std::ffi::OsString]) -> i32 {
    #[cfg(windows)]
    attach_console();
    let args = std::iter::once(format!("nuvira {sub}").into()).chain(rest.iter().cloned());
    let result = match sub {
        "agent" => nuvira_agent::cli::run(args),
        "viewer" => nuvira_viewer::run(args),
        "access" => access_ui::run(rest),
        _ => nuvira_service::run(args),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            // "@key" messages (as `@install.managed`) are shown translated.
            print_err(&format!("error: {}\n", nuvira_i18n::message(&format!("{e:#}"))));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn a_window_is_brought_inside_the_work_area() {
        // Inside, or out by the invisible border only: left alone.
        assert_eq!(fit(100, 640, 0, 752, 16), (100, 640));
        assert_eq!(fit(-7, 766, 0, 752, 16), (-7, 766));
        // Under the taskbar, off the top, on a second monitor to the left.
        assert_eq!(fit(236, 640, 0, 752, 16), (112, 640));
        assert_eq!(fit(-90, 640, 0, 752, 16), (0, 640));
        assert_eq!(fit(-400, 900, -1280, 1280, 16), (-900, 900));
        // Taller than the screen: as tall as the screen.
        assert_eq!(fit(50, 900, 0, 752, 16), (0, 752));
    }
}
