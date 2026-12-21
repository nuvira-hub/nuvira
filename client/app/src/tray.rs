//! The app's icon: in the notification area on Windows, in the menu bar on macOS,
//! a status icon (StatusNotifierItem, through libayatana-appindicator) on Linux.
//! Plan and decisions: nuvira-pro docs/internal/54-tray-icon.md.
//!
//! - It shows whether this computer is reachable and who is connected now, and its
//!   menu copies the ID, opens the app, ends the session, opens the chat, asks for
//!   support (Pro server with the support queue) and quits the app. Quitting the app
//!   leaves the service's agent running (unattended access), and the menu says so.
//! - Closing the window hides it while the icon is shown (D1); the first time the
//!   window says where the app went.
//! - `--hidden` (the start at login of installations with the service, D2) starts
//!   with the window hidden; without the service installed it does not start at all.
//! - The organisation can hide the icon: the local policy `NoTray` / `no_tray` or the
//!   Pro rule `no_tray`. During a session the icon is shown anyway (D3). The Pro rule
//!   comes from the agent, so the last one received is remembered for its server
//!   (`tray-rule.json` in the data folder) and used from the start until the agent
//!   says otherwise: the icon does not appear while the agent cannot be reached. The
//!   local policy is read live and never saved.
//! - Linux without a StatusNotifierItem host (stock GNOME without the AppIndicator
//!   extension) shows no icon: the app works as before, a log line says it (D4).
//!
//! The icon follows the interface's state: [`changed`] is called by
//! `NuviraApp::update` with every new state, and a timer looks again every few
//! seconds (language, policies, Linux's host).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nuvira_agent::AgentCommand;
use nuvira_i18n::{t, tf};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WindowEvent};
use tracing::{info, warn};

use crate::{NuviraApp, UiState};

/// The argument of the start at login: the window stays hidden.
pub(crate) const HIDDEN_ARG: &str = "--hidden";

/// Started with [`HIDDEN_ARG`].
pub(crate) fn hidden_start() -> bool {
    std::env::args_os().skip(1).any(|a| a == HIDDEN_ARG)
}

/// What the icon shows, from the interface's state.
#[derive(Debug, Clone, Default, PartialEq)]
struct Inputs {
    id: Option<String>,
    online: bool,
    /// The technician connected now (address book name — computer name, else ID).
    session: Option<String>,
    service: bool,
    support: bool,
}

/// What is on screen: rebuilt only when it changes.
#[derive(Debug, Clone, PartialEq)]
struct View {
    lang: &'static str,
    inputs: Inputs,
    since: String,
    visible: bool,
}

#[derive(Default)]
struct Tray {
    icon: Option<TrayIcon>,
    inputs: Inputs,
    /// When the session in progress started (local HH:MM), for the menu.
    since: String,
    shown: Option<View>,
    /// The organisation's local policy (`NoTray`), read at start and every minute.
    policy: bool,
    policy_read: Option<Instant>,
    /// The server of the settings (empty: the public one), whose Pro rule is remembered.
    server: Option<String>,
}

static TRAY: Mutex<Option<Tray>> = Mutex::new(None);
/// The Pro rule `no_tray`, from the agent's rules.
static RULE: AtomicBool = AtomicBool::new(false);
/// Linux: a StatusNotifierItem host is there, so the icon can be seen.
static HOST: AtomicBool = AtomicBool::new(!cfg!(target_os = "linux"));
/// The app's own clipboard owner, kept while the app runs (on X11 the text lives
/// as long as its owner).
static CLIPBOARD: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

fn with_tray<T>(f: impl FnOnce(&mut Tray) -> T) -> T {
    let mut tray = TRAY.lock().expect("tray");
    f(tray.get_or_insert_with(Tray::default))
}

/// The name shown: the customisation's, else NuviraHub.
fn app_name() -> String {
    crate::branding::get()
        .map(|b| b.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "NuviraHub".into())
}

/// Builds the icon and shows the window unless started hidden. From `setup`.
pub(crate) fn init(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let handle = app.clone();
        window.on_window_event(move |event| {
            if let WindowEvent::CloseRequested { api, .. } = event
                && keeps_running()
            {
                api.prevent_close();
                close_to_icon(&handle);
            }
        });
        if hidden_start() {
            info!("started hidden (start at login)");
        } else {
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
    // Before the icon is made: hidden from the first instant when the rule was on.
    let server = app.state::<NuviraApp>().ui.lock().expect("state").server.clone();
    let rule = remembered_rule(&rule_path(), &server);
    if rule {
        info!("Pro rule no_tray remembered for this server: on until the agent says otherwise");
    }
    RULE.store(rule, Ordering::Relaxed);
    with_tray(|tray| {
        tray.policy = nuvira_service_policy();
        tray.policy_read = Some(Instant::now());
        tray.server = Some(server);
    });
    if available() {
        build(app);
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut tick = 0u32;
        loop {
            #[cfg(target_os = "linux")]
            if tick.is_multiple_of(5) {
                let host = sni_host().await;
                if HOST.swap(host, Ordering::Relaxed) != host || tick == 0 {
                    if host && with_tray(|tray| tray.icon.is_some()) {
                        info!("status icon shown (StatusNotifierItem host found)");
                    } else if host {
                        // Without libayatana-appindicator3 (logged when starting).
                        info!(
                            "StatusNotifierItem host found, but no status icon: closing the window quits the app"
                        );
                    } else {
                        info!(
                            "no StatusNotifierItem host on this desktop (stock GNOME without the AppIndicator \
                             extension?): no status icon, closing the window quits the app"
                        );
                    }
                }
            }
            let read_policy =
                with_tray(|tray| tray.policy_read.is_none_or(|at| at.elapsed() > Duration::from_secs(60)));
            if read_policy {
                let policy =
                    tauri::async_runtime::spawn_blocking(nuvira_service_policy).await.unwrap_or(false);
                with_tray(|tray| {
                    tray.policy = policy;
                    tray.policy_read = Some(Instant::now());
                });
            }
            render(&app);
            tick = tick.wrapping_add(1);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

/// The local policy of the organisation hides the icon.
fn nuvira_service_policy() -> bool {
    #[cfg(any(windows, unix))]
    return nuvira_service::policy::read().no_tray;
    #[cfg(not(any(windows, unix)))]
    false
}

/// The icon can be made on this system. Linux: libayatana-appindicator (or the
/// older libappindicator) must be there, or the tray library stops the program;
/// the tar.gz runs without it.
fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        let found = ["libayatana-appindicator3.so.1", "libappindicator3.so.1"].iter().any(|name| {
            let name = std::ffi::CString::new(*name).expect("library name");
            // SAFETY: a library name; the handle is closed at once (the tray library
            // opens it again).
            let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY) };
            if !handle.is_null() {
                unsafe { libc::dlclose(handle) };
            }
            !handle.is_null()
        });
        if !found {
            info!("no status icon: libayatana-appindicator3 is not installed");
        }
        found
    }
    #[cfg(not(target_os = "linux"))]
    true
}

fn build(app: &AppHandle) {
    let builder = TrayIconBuilder::with_id("main")
        .icon(icon(State::Unreachable))
        .icon_as_template(template())
        .tooltip(app_name())
        // Windows: left click opens the app, right click the menu. macOS: the menu.
        .show_menu_on_left_click(!cfg!(windows))
        .on_menu_event(on_menu)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    match builder.build(app) {
        Ok(icon) => {
            info!("tray icon created");
            with_tray(|tray| tray.icon = Some(icon));
            render(app);
        }
        Err(e) => warn!("tray icon not created: {e}"),
    }
}

/// A new state of the interface (from `NuviraApp::update`).
pub(crate) fn changed(app: &AppHandle, ui: &UiState) {
    let inputs = Inputs {
        id: ui.device_id.clone(),
        online: ui.status == "online",
        session: ui.session.as_ref().map(|s| {
            // The address book name first (docs/17-address-book.md), then the computer's.
            let book = crate::address_book::book_name_of(&ui.books, &s.viewer_id);
            let computer = s.viewer_name.trim();
            match (book.is_empty(), computer.is_empty()) {
                (false, false) if book != computer => format!("{book} — {computer}"),
                (false, _) => book,
                (true, false) => computer.to_string(),
                (true, true) => s.viewer_id.clone(),
            }
        }),
        service: ui.service,
        support: ui.features.iter().any(|f| f == "pro.support_queue") && ui.controllable,
    };
    let differs = with_tray(|tray| {
        if inputs.session.is_some() && tray.inputs.session != inputs.session {
            tray.since = local_hhmm();
        }
        let mut differs = tray.inputs != inputs;
        tray.inputs = inputs;
        // Another server: its own remembered rule (none: shown) until its rules come.
        if tray.server.as_deref().is_some_and(|s| !same_server(s, &ui.server)) {
            let rule = remembered_rule(&rule_path(), &ui.server);
            RULE.store(rule, Ordering::Relaxed);
            info!(rule, "server changed: the remembered Pro rule no_tray of the new one");
            differs = true;
        }
        tray.server = Some(ui.server.clone());
        differs
    });
    if differs {
        render(app);
    }
}

/// The Pro rule `no_tray` (the agent's rules of the server).
pub(crate) fn set_rule(app: &AppHandle, on: bool) {
    if let Some(server) = with_tray(|tray| tray.server.clone()) {
        remember_rule(&rule_path(), &server, on);
    }
    if RULE.swap(on, Ordering::Relaxed) != on {
        info!(on, "Pro rule no_tray");
        render(app);
    }
}

/// The last Pro rule `no_tray` received and its server: kept only while the rule is
/// on (off: no file).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct RememberedRule {
    server: String,
    no_tray: bool,
}

fn rule_path() -> std::path::PathBuf {
    nuvira_transport::identity::data_dir().join("tray-rule.json")
}

fn same_server(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

fn read_rule(path: &std::path::Path) -> Option<RememberedRule> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// The rule remembered for `server` (another server's, or none: off).
fn remembered_rule(path: &std::path::Path, server: &str) -> bool {
    read_rule(path).is_some_and(|r| r.no_tray && same_server(&r.server, server))
}

/// Keeps the rule received from `server`: written when on (and not already there),
/// removed when off.
fn remember_rule(path: &std::path::Path, server: &str, on: bool) {
    if !on {
        if path.exists() {
            match std::fs::remove_file(path) {
                Ok(()) => info!("Pro rule no_tray off: no longer remembered"),
                Err(e) => warn!("remembered Pro rule not removed: {e}"),
            }
        }
        return;
    }
    if remembered_rule(path, server) {
        return;
    }
    let rule = RememberedRule { server: server.trim().to_string(), no_tray: true };
    let written = serde_json::to_vec(&rule).map_err(std::io::Error::other).and_then(|data| {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, path)
    });
    match written {
        Ok(()) => info!("Pro rule no_tray remembered for this server"),
        Err(e) => warn!("Pro rule no_tray not remembered: {e}"),
    }
}

/// Hidden by the organisation (policy or Pro rule).
fn hidden_by_policy(tray: &Tray) -> bool {
    tray.policy || RULE.load(Ordering::Relaxed)
}

/// The icon is there and can be seen: the window may go to it.
fn keeps_running() -> bool {
    HOST.load(Ordering::Relaxed)
        && with_tray(|tray| tray.icon.is_some() && tray.shown.as_ref().is_some_and(|v| v.visible))
}

fn render(app: &AppHandle) {
    let view = with_tray(|tray| {
        tray.icon.as_ref()?;
        let view = View {
            lang: nuvira_i18n::lang(),
            inputs: tray.inputs.clone(),
            since: tray.since.clone(),
            // Hidden by the organisation, but never while somebody is connected.
            visible: !hidden_by_policy(tray) || tray.inputs.session.is_some(),
        };
        if tray.shown.as_ref() == Some(&view) {
            return None;
        }
        tray.shown = Some(view.clone());
        Some(view)
    });
    let Some(view) = view else { return };
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || apply(&app2, &view));
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Ready,
    Session,
    Unreachable,
}

fn apply(app: &AppHandle, view: &View) {
    let Some(icon) = with_tray(|tray| tray.icon.clone()) else { return };
    let name = app_name();
    let inputs = &view.inputs;
    let (state, state_text) = match (&inputs.session, inputs.online) {
        (Some(who), _) => (State::Session, tf("tray.session", &[("name", who), ("time", &view.since)])),
        (None, true) => (State::Ready, t("tray.ready")),
        (None, false) => (State::Unreachable, t("tray.unreachable")),
    };
    let header = match &inputs.id {
        Some(id) => tf("tray.header", &[("name", &name), ("id", &format_id(id))]),
        None => name.clone(),
    };
    match menu(app, &header, &state_text, inputs, &name) {
        Ok(menu) => {
            if let Err(e) = icon.set_menu(Some(menu)) {
                warn!("tray menu not set: {e}");
            }
        }
        Err(e) => warn!("tray menu not made: {e}"),
    }
    let _ = icon.set_icon(Some(self::icon(state)));
    let _ = icon.set_icon_as_template(template());
    let _ = icon.set_tooltip(Some(format!("{name} — {state_text}")));
    let _ = icon.set_visible(view.visible);
    info!(state = ?state, visible = view.visible, "tray icon updated");
}

fn menu(
    app: &AppHandle,
    header: &str,
    state: &str,
    inputs: &Inputs,
    name: &str,
) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(app, "header", header, false, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "state", state, false, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "copy_id", t("tray.copy_id"), inputs.id.is_some(), None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "open", tf("tray.open", &[("name", name)]), true, None::<&str>)?)?;
    if inputs.session.is_some() {
        menu.append(&PredefinedMenuItem::separator(app)?)?;
        menu.append(&MenuItem::with_id(app, "end_session", t("tray.end_session"), true, None::<&str>)?)?;
        menu.append(&MenuItem::with_id(app, "chat", t("tray.chat"), true, None::<&str>)?)?;
    }
    // Not while somebody is connected, nor while the request could not be sent.
    if inputs.support && inputs.session.is_none() && inputs.online {
        menu.append(&MenuItem::with_id(app, "support", t("tray.support"), true, None::<&str>)?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    let quit = if inputs.service {
        tf("tray.quit_service", &[("name", name)])
    } else {
        tf("tray.quit", &[("name", name)])
    };
    menu.append(&MenuItem::with_id(app, "quit", quit, true, None::<&str>)?)?;
    Ok(menu)
}

fn on_menu(app: &AppHandle, event: tauri::menu::MenuEvent) {
    match event.id().as_ref() {
        "copy_id" => {
            let id = with_tray(|tray| tray.inputs.id.clone());
            if let Some(id) = id {
                copy(&id);
            }
        }
        "open" => show_main(app),
        "end_session" => {
            info!("session ended from the tray icon");
            app.state::<NuviraApp>().send(AgentCommand::EndSession);
        }
        "chat" => {
            show_main(app);
            let _ = app.emit("tray", "chat");
        }
        "support" => {
            show_main(app);
            let _ = app.emit("tray", "support");
        }
        "quit" => {
            info!("quit from the tray icon");
            app.exit(0);
        }
        _ => {}
    }
}

fn copy(text: &str) {
    let mut clipboard = CLIPBOARD.lock().expect("clipboard");
    if clipboard.is_none() {
        *clipboard = arboard::Clipboard::new().map_err(|e| warn!("clipboard not available: {e}")).ok();
    }
    if let Some(clipboard) = clipboard.as_mut()
        && let Err(e) = clipboard.set_text(text.to_string())
    {
        warn!("ID not copied: {e}");
    }
}

/// Brings the window back (without asking for attention as a request does).
pub(crate) fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// The close button while the icon is shown: the window goes, the app stays. The
/// first time the window says where it went (and hides itself after "OK").
fn close_to_icon(app: &AppHandle) {
    let marker = nuvira_transport::identity::data_dir().join("tray-notice-shown");
    if marker.exists() {
        hide_main(app);
        return;
    }
    let _ = std::fs::write(&marker, b"");
    info!("window closed to the tray icon: notice shown once");
    if app.emit("tray", "close_notice").is_err() {
        hide_main(app);
    }
}

fn hide_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

/// "OK" of the notice: the window goes to the icon.
#[tauri::command]
pub(crate) fn tray_hide(app: AppHandle) {
    hide_main(&app);
}

/// The notice's text for this system.
#[tauri::command]
pub(crate) fn tray_notice() -> String {
    let key = if cfg!(windows) {
        "tray.notice_windows"
    } else if cfg!(target_os = "macos") {
        "tray.notice_macos"
    } else {
        "tray.notice_linux"
    };
    tf(key, &[("name", &app_name())])
}

fn format_id(id: &str) -> String {
    if id.len() == 9 && id.chars().all(|c| c.is_ascii_digit()) {
        format!("{} {} {}", &id[..3], &id[3..6], &id[6..])
    } else {
        id.to_string()
    }
}

#[cfg(unix)]
fn local_hhmm() -> String {
    // SAFETY: time and localtime_r with valid pointers.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

#[cfg(windows)]
fn local_hhmm() -> String {
    // SAFETY: no preconditions.
    let now = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:02}:{:02}", now.wHour, now.wMinute)
}

/// Linux: a StatusNotifierItem host is registered (KDE, Cinnamon, XFCE, MATE,
/// Budgie, Ubuntu's GNOME; stock GNOME only with the AppIndicator extension).
#[cfg(target_os = "linux")]
async fn sni_host() -> bool {
    async fn ask() -> zbus::Result<bool> {
        let conn = zbus::Connection::session().await?;
        let proxy = zbus::fdo::PropertiesProxy::builder(&conn)
            .destination("org.kde.StatusNotifierWatcher")?
            .path("/StatusNotifierWatcher")?
            .build()
            .await?;
        let iface = zbus::names::InterfaceName::try_from("org.kde.StatusNotifierWatcher")?;
        let value = proxy.get(iface, "IsStatusNotifierHostRegistered").await?;
        Ok(bool::try_from(value).unwrap_or(false))
    }
    ask().await.unwrap_or(false)
}

// --- the images -------------------------------------------------------------

/// Size of the images made (the system scales them to the notification area).
const SIZE: usize = 32;

/// macOS: a monochrome template image, which follows the light or dark menu bar.
/// Not for a customisation's logo (its colours are its own).
fn template() -> bool {
    cfg!(target_os = "macos") && base_logo().is_none()
}

fn icon(state: State) -> Image<'static> {
    let (mut rgba, size) = match base_logo() {
        Some(logo) => (logo, SIZE),
        None => (standard(), SIZE),
    };
    if template() {
        to_template(&mut rgba);
    }
    match state {
        State::Ready => {}
        State::Session => badge(&mut rgba, size, template()),
        State::Unreachable => grey(&mut rgba),
    }
    Image::new_owned(rgba, size as u32, size as u32)
}

/// The NuviraHub icon, SIZE x SIZE.
fn standard() -> Vec<u8> {
    static PNG: &[u8] = include_bytes!("../icons/128x128.png");
    decode(PNG).map(|(w, h, rgba)| resize(&rgba, w, h, SIZE)).unwrap_or_else(|| vec![0x13; SIZE * SIZE * 4])
}

/// The customisation's logo (a PNG), SIZE x SIZE, if any.
fn base_logo() -> Option<Vec<u8>> {
    use base64::Engine;
    static LOGO: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    LOGO.get_or_init(|| {
        let data = crate::branding::get()?.logo.strip_prefix("data:image/png;base64,")?.to_string();
        let png = base64::engine::general_purpose::STANDARD.decode(data.trim()).ok()?;
        let (w, h, rgba) = decode(&png)?;
        info!("tray icon: the customisation's logo");
        Some(resize(&rgba, w, h, SIZE))
    })
    .clone()
}

fn decode(png: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let (w, h) = (reader.info().width as usize, reader.info().height as usize);
    if w == 0 || h == 0 || w * h > 4096 * 4096 {
        return None;
    }
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buffer).ok()?;
    buffer.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        png::ColorType::Rgba => buffer,
        png::ColorType::Rgb => {
            buffer.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [r, g, b, 255]).collect()
        }
        png::ColorType::GrayscaleAlpha => {
            buffer.as_chunks::<2>().0.iter().flat_map(|&[g, a]| [g, g, g, a]).collect()
        }
        png::ColorType::Grayscale => buffer.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((w, h, rgba))
}

/// Area average into a square of `size`, keeping the aspect ratio (centred).
fn resize(src: &[u8], w: usize, h: usize, size: usize) -> Vec<u8> {
    let mut out = vec![0u8; size * size * 4];
    let scale = w.max(h) as f32 / size as f32;
    let (ow, oh) =
        (((w as f32 / scale).round() as usize).max(1), ((h as f32 / scale).round() as usize).max(1));
    let (ox, oy) = ((size - ow.min(size)) / 2, (size - oh.min(size)) / 2);
    for y in 0..oh.min(size) {
        for x in 0..ow.min(size) {
            let (x0, x1) = ((x as f32 * scale) as usize, (((x + 1) as f32 * scale) as usize).clamp(1, w));
            let (y0, y1) = ((y as f32 * scale) as usize, (((y + 1) as f32 * scale) as usize).clamp(1, h));
            let mut acc = [0u64; 4];
            let mut n = 0u64;
            for sy in y0.min(h - 1)..y1.max(y0 + 1).min(h) {
                for sx in x0.min(w - 1)..x1.max(x0 + 1).min(w) {
                    let p = &src[(sy * w + sx) * 4..][..4];
                    let a = p[3] as u64;
                    // Premultiplied, so transparent pixels do not darken the edges.
                    acc[0] += p[0] as u64 * a;
                    acc[1] += p[1] as u64 * a;
                    acc[2] += p[2] as u64 * a;
                    acc[3] += a;
                    n += 1;
                }
            }
            let o = &mut out[((oy + y) * size + ox + x) * 4..][..4];
            for c in 0..3 {
                o[c] = acc[c].checked_div(acc[3]).unwrap_or(0) as u8;
            }
            o[3] = (acc[3] / n.max(1)) as u8;
        }
    }
    out
}

/// macOS template: black, the light parts of the icon cut out (the "N").
fn to_template(rgba: &mut [u8]) {
    for p in rgba.as_chunks_mut::<4>().0 {
        let light = p[0].min(p[1]).min(p[2]) as u32;
        p[3] = (p[3] as u32 * (255 - light) / 255) as u8;
        p[0] = 0;
        p[1] = 0;
        p[2] = 0;
    }
}

/// Session in progress: a dot in the lower right corner, with a clear ring.
fn badge(rgba: &mut [u8], size: usize, template: bool) {
    let r = size as f32 * 0.24;
    let (cx, cy) = (size as f32 - r - 0.5, size as f32 - r - 0.5);
    let ring = r + size as f32 * 0.07;
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let p = &mut rgba[(y * size + x) * 4..][..4];
            if d <= r {
                // Green on Windows and Linux; black (shape only) in a template.
                p.copy_from_slice(if template { &[0, 0, 0, 255] } else { &[0x2e, 0xb8, 0x5c, 255] });
            } else if d <= ring {
                if template {
                    p[3] = 0;
                } else {
                    p.copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
    }
}

/// Not reachable: grey and faded.
fn grey(rgba: &mut [u8]) {
    for p in rgba.as_chunks_mut::<4>().0 {
        let l = ((p[0] as u32 * 30 + p[1] as u32 * 59 + p[2] as u32 * 11) / 100) as u8;
        let l = 96 + l / 2;
        p[0] = l;
        p[1] = l;
        p[2] = l;
        p[3] = (p[3] as u32 * 3 / 4) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_have_the_size() {
        for state in [State::Ready, State::Session, State::Unreachable] {
            let image = icon(state);
            assert_eq!((image.width(), image.height()), (SIZE as u32, SIZE as u32));
            assert_eq!(image.rgba().len(), SIZE * SIZE * 4);
        }
        // The session's dot is green in the corner (not a template outside macOS).
        if !cfg!(target_os = "macos") {
            let image = icon(State::Session);
            let p = &image.rgba()[((SIZE - 5) * SIZE + SIZE - 5) * 4..][..4];
            assert_eq!(p, [0x2e, 0xb8, 0x5c, 255]);
        }
    }

    #[test]
    fn resize_keeps_aspect() {
        // 4x2 red: the 32x32 image has it in the middle rows, transparent above.
        let src: Vec<u8> = std::iter::repeat_n([255u8, 0, 0, 255], 8).flatten().collect();
        let out = resize(&src, 4, 2, 32);
        assert_eq!(&out[..4], &[0, 0, 0, 0]);
        assert_eq!(&out[(16 * 32 + 16) * 4..][..4], &[255, 0, 0, 255]);
    }

    /// The Pro rule is remembered for its server only, and forgotten when off.
    #[test]
    fn pro_rule_remembered_per_server() {
        let dir = std::env::temp_dir().join(format!("nuvira-tray-rule-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tray-rule.json");
        // Nothing received yet: shown.
        assert!(!remembered_rule(&path, "pro.example.com"));
        remember_rule(&path, "pro.example.com", true);
        assert!(remembered_rule(&path, "pro.example.com"));
        assert!(remembered_rule(&path, " PRO.example.com "), "same server, other spelling");
        // Another server (or the public one, empty): not this one's rule.
        assert!(!remembered_rule(&path, "other.example.com"));
        assert!(!remembered_rule(&path, ""));
        // Received again: the file is left as it is.
        let before = std::fs::read(&path).unwrap();
        remember_rule(&path, "PRO.example.com", true);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // The rule of another server replaces the old one.
        remember_rule(&path, "other.example.com", true);
        assert!(remembered_rule(&path, "other.example.com") && !remembered_rule(&path, "pro.example.com"));
        // Off: forgotten.
        remember_rule(&path, "other.example.com", false);
        assert!(!path.exists() && !remembered_rule(&path, "other.example.com"));
        remember_rule(&path, "other.example.com", false);
        // A file that cannot be read: off, and replaced when the rule comes again.
        std::fs::write(&path, b"{ broken").unwrap();
        assert!(!remembered_rule(&path, "other.example.com"));
        remember_rule(&path, "other.example.com", true);
        assert!(remembered_rule(&path, "other.example.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_are_grouped() {
        assert_eq!(format_id("123456789"), "123 456 789");
        assert_eq!(format_id("rossi-pc"), "rossi-pc");
    }
}
