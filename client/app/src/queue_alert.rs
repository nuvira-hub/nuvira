//! A system notification for a new support request the technician can take
//! (NuviraHub Pro, feature "pro.support_queue"), also with the window hidden
//! behind the tray icon, as TeamViewer and ScreenConnect do. Clicking it opens the
//! support queue (`invite::open_queue`). The app's own dot and window attention
//! stay in the page (support.js); this looks at the queue from Rust, so that a
//! hidden window's timers do not delay it.
//!
//! Windows: a toast under the app's AppUserModelID, registered for the user in
//! HKCU\Software\Classes\AppUserModelId (name and icon, as Microsoft documents for
//! unpackaged apps). Linux: org.freedesktop.Notifications. macOS:
//! UNUserNotificationCenter (queue_alert_mac.rs).

use std::collections::HashSet;
use std::time::Duration;

use nuvira_i18n::{t, tf};
use tauri::{AppHandle, Manager};
use tracing::info;

use crate::NuviraApp;

/// How often the queue is looked at (as the page does).
const EVERY: Duration = Duration::from_secs(10);

/// The app's identifier (tauri.conf.json), also its AppUserModelID and its Linux
/// desktop entry and icon.
#[cfg_attr(target_os = "macos", allow(dead_code))]
const APP_ID: &str = "io.github.nuvira-hub.nuvira";

pub(crate) fn start(app: &AppHandle) {
    #[cfg(windows)]
    win::register();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut seen = HashSet::new();
        loop {
            tokio::time::sleep(EVERY).await;
            check(&app, &mut seen).await;
        }
    });
}

/// The name people know the app by (a customised program has its own).
#[cfg(not(target_os = "macos"))]
fn app_name() -> String {
    crate::branding::get()
        .map(|b| b.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "NuviraHub".into())
}

async fn check(app: &AppHandle, seen: &mut HashSet<String>) {
    let me = {
        let state = app.state::<NuviraApp>();
        let ui = state.ui.lock().expect("state");
        ui.account
            .as_ref()
            .filter(|_| ui.features.iter().any(|f| f == "pro.support_queue"))
            .map(|a| a.username.clone())
    };
    let Some(me) = me else {
        seen.clear();
        return;
    };
    // macOS asks for the permission once a technician uses the queue.
    #[cfg(target_os = "macos")]
    {
        let app = app.clone();
        mac::prepare(move || crate::invite::open_queue(&app));
    }
    let Ok(requests) = crate::address_book::support_queue(app.clone()).await else { return };
    // Requests this technician can take: a plain one, or one from their own invitation.
    let mine: Vec<_> = requests.iter().filter(|r| r.takeable_by(&me)).collect();
    let fresh: Vec<_> = mine.iter().filter(|r| !seen.contains(r.id())).collect();
    seen.retain(|id| mine.iter().any(|r| r.id() == id));
    seen.extend(mine.iter().map(|r| r.id().to_string()));
    if fresh.is_empty() || window_in_front(app) {
        return;
    }
    let title = match fresh.as_slice() {
        [one] => tf("queue.alert_title", &[("name", one.name())]),
        many => tf("queue.alert_many", &[("n", &many.len().to_string())]),
    };
    let body = match fresh.as_slice() {
        [one] if !one.message().is_empty() => one.message().to_string(),
        _ => t("queue.alert_body"),
    };
    info!(requests = fresh.len(), "support request: system notification");
    show(app, &title, &body);
}

/// The window is on screen and in use: its dot is enough.
fn window_in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .is_some_and(|w| w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false))
}

#[cfg(windows)]
fn show(app: &AppHandle, title: &str, body: &str) {
    let (app, title, body) = (app.clone(), title.to_string(), body.to_string());
    // WinRT on a thread of its own, in the multithreaded apartment.
    std::thread::spawn(move || {
        if let Err(e) = win::show(&title, &body, move || crate::invite::open_queue(&app)) {
            tracing::warn!("system notification not shown: {e}");
        }
    });
}

#[cfg(target_os = "linux")]
fn show(app: &AppHandle, title: &str, body: &str) {
    let (app, title, body) = (app.clone(), title.to_string(), body.to_string());
    tauri::async_runtime::spawn(async move {
        if let Err(e) = linux::show(&app, &title, &body).await {
            tracing::warn!("system notification not shown: {e}");
        }
    });
}

#[cfg(target_os = "macos")]
#[path = "queue_alert_mac.rs"]
mod mac;

#[cfg(target_os = "macos")]
fn show(_app: &AppHandle, title: &str, body: &str) {
    mac::show(title, body);
}

#[cfg(windows)]
mod win {
    use std::sync::Mutex;

    use tracing::warn;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
        RegSetValueExW,
    };
    use windows::core::{HSTRING, PCWSTR};

    use super::{APP_ID, app_name};

    /// The toasts shown lately: their click handler lives as long as they do.
    static SHOWN: Mutex<Vec<ToastNotification>> = Mutex::new(Vec::new());

    /// The app's name and icon for its toasts (current user, no administrator).
    pub(super) fn register() {
        let icon = nuvira_transport::identity::data_dir().join("notification-icon.png");
        if let Err(e) = std::fs::write(&icon, include_bytes!("../icons/128x128.png")) {
            warn!("notification icon not written: {e}");
        }
        let key = format!(r"Software\Classes\AppUserModelId\{APP_ID}");
        let values = [("DisplayName", app_name()), ("IconUri", icon.to_string_lossy().into_owned())];
        unsafe {
            let mut hkey = HKEY::default();
            let key = HSTRING::from(key);
            if RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
            .is_err()
            {
                warn!("notifications: the app's AppUserModelId not registered");
                return;
            }
            for (name, value) in values {
                let name = HSTRING::from(name);
                let data: Vec<u8> = value.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect();
                let _ = RegSetValueExW(hkey, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&data));
            }
            let _ = RegCloseKey(hkey);
        }
    }

    fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
    }

    pub(super) fn show(
        title: &str,
        body: &str,
        on_click: impl Fn() + Send + 'static,
    ) -> windows::core::Result<()> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let xml = XmlDocument::new()?;
        xml.LoadXml(&HSTRING::from(format!(
            r#"<toast activationType="foreground" launch="queue"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
            escape(title),
            escape(body)
        )))?;
        let toast = ToastNotification::CreateToastNotification(&xml)?;
        toast.Activated(&TypedEventHandler::new(move |_, _| {
            on_click();
            Ok(())
        }))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)?;
        let mut shown = SHOWN.lock().expect("toasts");
        shown.push(toast);
        let extra = shown.len().saturating_sub(10);
        shown.drain(..extra);
        Ok(())
    }

    /// Shows a real toast (it appears on the screen for a few seconds) and finds it
    /// in Windows' notification history: `cargo test --release -p nuvira-app toast -- --ignored`.
    #[test]
    #[ignore = "shows a notification on the screen"]
    fn toast_is_shown() {
        register();
        show("NuviraHub test", "queue_alert.rs", || {}).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        let history = ToastNotificationManager::History().unwrap();
        let shown = history.GetHistoryWithId(&HSTRING::from(APP_ID)).unwrap().Size().unwrap();
        history.ClearWithId(&HSTRING::from(APP_ID)).unwrap();
        assert!(shown >= 1, "no toast in the history");
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::time::Duration;

    use futures_util::StreamExt;
    use tauri::AppHandle;
    use zbus::zvariant::Value;

    use super::{APP_ID, app_name};

    /// A click is listened for this long (the notification usually goes before).
    const LISTEN: Duration = Duration::from_secs(30 * 60);

    pub(super) async fn show(app: &AppHandle, title: &str, body: &str) -> zbus::Result<()> {
        let conn = zbus::Connection::session().await?;
        let proxy = zbus::Proxy::new(
            &conn,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await?;
        // Listened for before the notification exists, not to miss a quick click.
        let mut invoked = proxy.receive_signal("ActionInvoked").await?;
        let mut closed = proxy.receive_signal("NotificationClosed").await?;
        let mut hints: HashMap<&str, Value> = HashMap::new();
        hints.insert("desktop-entry", Value::from(APP_ID));
        hints.insert("urgency", Value::from(1u8));
        let open = nuvira_i18n::t("queue.alert_open");
        // "default" is a click on the notification (GNOME, KDE); Cinnamon only takes
        // actions with a button, so the same one also has its button.
        let actions = vec!["default", open.as_str(), "open", open.as_str()];
        let id: u32 =
            proxy.call("Notify", &(app_name(), 0u32, APP_ID, title, body, actions, hints, -1i32)).await?;
        let app = app.clone();
        let wait = async move {
            loop {
                tokio::select! {
                    Some(m) = invoked.next() => {
                        if let Ok((nid, _key)) = m.body().deserialize::<(u32, String)>() {
                            if nid == id {
                                crate::invite::open_queue(&app);
                                return;
                            }
                        }
                    }
                    Some(m) = closed.next() => {
                        if m.body().deserialize::<(u32, u32)>().is_ok_and(|(nid, _)| nid == id) {
                            return;
                        }
                    }
                    else => return,
                }
            }
        };
        let _ = tokio::time::timeout(LISTEN, wait).await;
        Ok(())
    }
}
