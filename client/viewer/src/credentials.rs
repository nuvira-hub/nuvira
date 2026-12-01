//! Saved credentials (S6, NuviraHub Pro, feature "pro.credentials"): a password
//! kept by the server is typed by the agent into the remote sign-in, lock screen
//! or UAC prompt, without the technician ever seeing it.
//!
//! The viewer never gets the password. It asks the server, on an API connection of
//! its own signed in with the technician's account (the app's sign-in token,
//! `NUVIRA_ACCOUNT_TOKEN`) and registered with the viewer's own key (the server
//! checks that this device is the viewer of the session), for the credentials the
//! account may use on the computer (`CredentialsFor`: names and user names) and to
//! type one (`UseCredential`: only its ID). The server sends it to the agent on the
//! agent's own connection; the agent tells the outcome in the session
//! (`CredentialState`), shown here as a notice and kept in the recording's events.
//!
//! The "Saved credentials" window (`credentials.html`) lists them with two buttons
//! each. Its page sends JSON messages (`{"op": "use", ...}`), which reach the event
//! loop as [`NetEvent::CredentialsPage`]; the state goes back with `cr.update(...)`.
//! The API calls run on a thread of their own ([`spawn_worker`]), whose answers come
//! back as [`NetEvent::CredentialsAnswer`].

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nuvira_proto::v1 as pb;
use nuvira_proto::v1::{api_request::Call, api_response};
use nuvira_transport::Fingerprint;
use nuvira_transport::signal::TransportMode;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::{self, UnboundedSender};
use tracing::{info, warn};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{Rect, WebContext, WebView, WebViewBuilder};

use crate::net::NetEvent;

const HTML: &str = include_str!("credentials.html");

/// Without an answer of the agent in this time another credential may be sent (the
/// server's request is valid 60 s).
const PENDING_FOR: Duration = Duration::from_secs(70);

/// The server's module for saved credentials.
pub const FEATURE: &str = "pro.credentials";

/// How to reach the server the session went through, with the technician's
/// account: known once the session has its route. No `Debug`: it holds the token.
#[derive(Clone)]
pub struct Access {
    pub server_name: String,
    pub server: SocketAddr,
    pub ws_url: String,
    pub transport: TransportMode,
    /// The server's certificate as the session saw it.
    pub fingerprint: Fingerprint,
    /// The viewer's key: the server knows the session's viewer by it.
    pub identity: PathBuf,
    /// The app's sign-in to the Pro account; `None`: not signed in.
    pub token: Option<String>,
    /// Route.session_id.
    pub session_id: String,
    /// The remote computer's ID (Route.peer_id; the ID typed when the server gave none).
    pub device_id: String,
}

impl Access {
    /// Only for a server with the module; the token as the app passed it (empty: none).
    pub fn for_server(
        features: &[String],
        token: &str,
        make: impl FnOnce(Option<String>) -> Access,
    ) -> Option<Access> {
        if !features.iter().any(|f| f == FEATURE) {
            return None;
        }
        let token = Some(token.trim().to_string()).filter(|t| !t.is_empty());
        Some(make(token))
    }
}

/// The toolbar item is shown: the server has the module, the agent can type
/// credentials (Hello.credentials) and the session allows it (Permissions.credentials).
/// Without a sign-in the window says how to sign in.
pub fn visible(server_feature: bool, agent: bool, allowed: bool) -> bool {
    server_feature && agent && allowed
}

/// The request for the credentials the account may use on `device_id`.
pub fn list_request(device_id: &str) -> Call {
    Call::CredentialsFor(pb::CredentialsFor { device_id: device_id.to_string() })
}

/// The request to type credential `id` in session `session_id`.
pub fn use_request(session_id: &str, id: &str, with_user: bool, enter: bool) -> Call {
    Call::UseCredential(pb::UseCredential {
        session_id: session_id.to_string(),
        credential_id: id.to_string(),
        with_user,
        enter,
    })
}

/// An error for people: `@key` (or `@key: detail`) translated, anything else as it is.
pub fn reason(error: &str) -> String {
    let error = error.trim();
    let Some(rest) = error.strip_prefix('@') else { return error.to_string() };
    let (key, detail) = match rest.split_once(':') {
        Some((key, detail)) => (key.trim(), detail.trim()),
        None => (rest, ""),
    };
    let text = nuvira_i18n::message(&format!("@{key}"));
    if detail.is_empty() { text } else { format!("{text}: {detail}") }
}

/// The notice in the session window for a CredentialState.
pub fn state_text(name: &str, ok: bool, error: &str) -> String {
    match ok {
        true => nuvira_i18n::tf("cred.typed", &[("name", name)]),
        false => nuvira_i18n::tf("cred.not_typed", &[("name", name), ("reason", &reason(error))]),
    }
}

/// Towards the API thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    List,
    Use { id: String, with_user: bool, enter: bool },
}

/// From the API thread (errors already for people).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    List(Result<Vec<Entry>, String>),
    /// The server sent credential `id` to the agent, or why not.
    Used {
        id: String,
        result: Result<(), String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    /// May be empty (password only).
    pub user: String,
}

/// The API calls on a thread of their own: the connection opens at the first
/// command and is opened again if it dropped.
pub fn spawn_worker(access: Access, proxy: EventLoopProxy<NetEvent>) -> Result<UnboundedSender<Cmd>> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
    std::thread::Builder::new().name("credentials".into()).spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                warn!("saved credentials: no runtime: {e}");
                return;
            }
        };
        runtime.block_on(async move {
            let mut client: Option<nuvira_transport::api::ApiClient> = None;
            while let Some(cmd) = rx.recv().await {
                let call = match &cmd {
                    Cmd::List => list_request(&access.device_id),
                    Cmd::Use { id, with_user, enter } => {
                        use_request(&access.session_id, id, *with_user, *enter)
                    }
                };
                let result = run(&access, &mut client, call).await.map_err(|e| reason(&format!("{e:#}")));
                let answer = match cmd {
                    Cmd::List => Answer::List(result.and_then(entries)),
                    Cmd::Use { id, .. } => Answer::Used { id, result: result.map(|_| ()) },
                };
                let _ = proxy.send_event(NetEvent::CredentialsAnswer(answer));
            }
        });
    })?;
    Ok(tx)
}

/// The credentials of an answer to CredentialsFor.
fn entries(result: Option<api_response::Result>) -> Result<Vec<Entry>, String> {
    match result {
        Some(api_response::Result::Credentials(c)) => {
            Ok(c.credentials.into_iter().map(|c| Entry { id: c.id, name: c.name, user: c.user }).collect())
        }
        // No credential for this computer.
        None => Ok(Vec::new()),
        Some(_) => Err(nuvira_i18n::t("cred.unexpected")),
    }
}

/// A call on the signed-in connection, opened (again) when needed.
async fn run(
    access: &Access,
    client: &mut Option<nuvira_transport::api::ApiClient>,
    call: Call,
) -> Result<Option<api_response::Result>> {
    let token = access.token.clone().with_context(|| nuvira_i18n::t("cred.sign_in"))?;
    if client.as_ref().is_none_or(|c| c.is_closed()) {
        *client = None;
        let path = access.identity.clone();
        let identity = tokio::task::spawn_blocking(move || {
            nuvira_transport::identity::Identity::load_or_create_within(
                &path,
                Some(std::time::Duration::from_secs(20)),
            )
        })
        .await??;
        let opened = nuvira_transport::api::ApiClient::connect_pinned(
            &access.server_name,
            access.server,
            &access.ws_url,
            access.transport,
            &identity,
            &nuvira_transport::device_name(),
            Some(access.fingerprint),
        )
        .await?;
        if let Err(e) = opened.call(Call::LoginToken(pb::LoginToken { token })).await {
            // Expired or revoked: the app signs in again.
            warn!("saved credentials: sign-in not accepted: {e:#}");
            anyhow::bail!("{}", nuvira_i18n::t("cred.sign_in_expired"));
        }
        info!("saved credentials: signed in on {}", access.server_name);
        *client = Some(opened);
    }
    let client = client.as_ref().context("no connection")?;
    client.call(call).await
}

struct Ui {
    window: Arc<Window>,
    webview: WebView,
    _context: WebContext,
}

#[derive(Default)]
pub struct Credentials {
    /// The server has the module (and how to reach it); `None` otherwise.
    access: Option<Access>,
    /// The agent can type credentials (Hello).
    offered: bool,
    /// The session allows it now (Permissions).
    allowed: bool,
    /// A session runs.
    connected: bool,
    worker: Option<UnboundedSender<Cmd>>,
    entries: Vec<Entry>,
    loaded: bool,
    loading: bool,
    /// The credential sent and when, until the agent tells the outcome.
    pending: Option<(String, Instant)>,
    /// The last outcome or error, and whether it is an error.
    status: Option<(String, bool)>,
    agent: String,
    ui: Option<Ui>,
}

impl Credentials {
    pub fn owns(&self, id: WindowId) -> bool {
        self.ui.as_ref().is_some_and(|ui| ui.window.id() == id)
    }

    /// The toolbar item.
    pub fn available(&self) -> bool {
        visible(self.access.is_some(), self.offered, self.allowed)
    }

    fn signed_in(&self) -> bool {
        self.access.as_ref().is_some_and(|a| a.token.is_some())
    }

    /// A credential was sent and its outcome is still awaited.
    fn waiting(&self) -> bool {
        self.pending.as_ref().is_some_and(|(_, since)| since.elapsed() < PENDING_FOR)
    }

    fn usable(&self) -> bool {
        self.connected && self.available() && self.signed_in()
    }

    pub fn set_agent(&mut self, agent: &str) {
        self.agent = agent.to_string();
        if let Some(ui) = &self.ui {
            ui.window.set_title(&nuvira_i18n::tf("cred.title_agent", &[("agent", agent)]));
        }
    }

    /// The server of the session that is starting (`None`: without the module, a
    /// session on the local network). A new session needs a new API connection.
    pub fn set_access(&mut self, access: Option<Access>, proxy: &EventLoopProxy<NetEvent>) {
        self.worker = None;
        self.pending = None;
        self.loading = false;
        let same_computer = match (&self.access, &access) {
            (Some(a), Some(b)) => a.device_id == b.device_id,
            _ => false,
        };
        if !same_computer {
            self.entries.clear();
            self.loaded = false;
        }
        self.access = access;
        if let Some(access) = self.access.clone().filter(|a| a.token.is_some()) {
            match spawn_worker(access, proxy.clone()) {
                Ok(worker) => self.worker = Some(worker),
                Err(e) => warn!("saved credentials: no thread: {e:#}"),
            }
        }
        self.push();
    }

    /// Connected: the agent can type them here or not; allowed once Permissions says so.
    pub fn connect(&mut self, offered: bool) {
        self.connected = true;
        self.offered = offered;
        self.allowed = false;
        self.push();
    }

    pub fn set_allowed(&mut self, allowed: bool) {
        let before = self.usable();
        self.allowed = allowed;
        // Allowed now with the window open: the list, if not there yet.
        if !before && self.usable() && self.ui.is_some() && !self.loaded {
            self.request(Cmd::List);
        }
        self.push();
    }

    /// The session ended (or connects again).
    pub fn disconnect(&mut self) {
        self.connected = false;
        self.worker = None;
        self.pending = None;
        self.loading = false;
        self.push();
    }

    fn request(&mut self, cmd: Cmd) {
        let Some(worker) = &self.worker else { return };
        if cmd == Cmd::List {
            self.loading = true;
        }
        let _ = worker.send(cmd);
    }

    pub fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<NetEvent>,
        owner: Option<&Window>,
    ) -> Result<()> {
        if let Some(ui) = &self.ui {
            ui.window.focus_window();
            return Ok(());
        }
        if !self.available() {
            return Ok(());
        }
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut attrs = crate::window_attributes()
            .with_title(nuvira_i18n::tf("cred.title_agent", &[("agent", &self.agent)]))
            .with_inner_size(winit::dpi::LogicalSize::new(520.0, 440.0));
        #[cfg(not(windows))]
        let _ = owner;
        // Above the session window, as the camera's.
        #[cfg(windows)]
        {
            let hwnd = owner
                .and_then(|o| winit::raw_window_handle::HasWindowHandle::window_handle(o).ok())
                .and_then(|h| match h.as_raw() {
                    winit::raw_window_handle::RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                    _ => None,
                });
            if let Some(hwnd) = hwnd {
                use winit::platform::windows::WindowAttributesExtWindows;
                attrs = attrs.with_owner_window(hwnd);
            }
        }
        let window = Arc::new(event_loop.create_window(attrs).context("credentials window")?);
        let data_dir =
            std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("nuvira").join("WebView2"));
        let mut context = WebContext::new(data_dir);
        let webview = crate::toolbar::retry_in_use(|| {
            let proxy = proxy.clone();
            WebViewBuilder::new_with_web_context(&mut context)
                .with_html(HTML)
                .with_background_color((0x1f, 0x25, 0x2b, 0xff))
                .with_bounds(full(&window))
                .with_initialization_script(crate::toolbar::init_script())
                .with_ipc_handler(move |request| {
                    let _ = proxy.send_event(NetEvent::CredentialsPage(request.body().clone()));
                })
                .build_as_child(&window)
        })
        .context("credentials WebView")?;
        window.focus_window();
        self.ui = Some(Ui { window, webview, _context: context });
        Ok(())
    }

    /// A message of the page; `true` when a credential was sent to be typed (the
    /// session window comes to the front, where the outcome shows).
    pub fn message(&mut self, body: &str) -> bool {
        let Ok(msg) = serde_json::from_str::<Value>(body) else { return false };
        match msg["op"].as_str() {
            Some("ready") => {
                if self.usable() && !self.loaded && !self.loading {
                    self.request(Cmd::List);
                }
                self.push();
            }
            Some("refresh") if self.usable() => {
                self.status = None;
                self.request(Cmd::List);
                self.push();
            }
            Some("use") if self.usable() && !self.waiting() => {
                let id = msg["id"].as_str().unwrap_or_default();
                let Some(entry) = self.entries.iter().find(|e| e.id == id) else { return false };
                let with_user = msg["with_user"].as_bool().unwrap_or(false) && !entry.user.is_empty();
                let enter = msg["enter"].as_bool().unwrap_or(true);
                // Never the password, which the viewer does not have; not even the user name.
                info!(credential = entry.name, with_user, enter, "saved credential asked to be typed");
                self.pending = Some((entry.name.clone(), Instant::now()));
                self.status = Some((nuvira_i18n::tf("cred.sending", &[("name", &entry.name)]), false));
                self.request(Cmd::Use { id: id.to_string(), with_user, enter });
                self.push();
                return true;
            }
            _ => {}
        }
        false
    }

    /// An answer of the API thread.
    pub fn answer(&mut self, answer: Answer) {
        match answer {
            Answer::List(Ok(entries)) => {
                self.loading = false;
                self.loaded = true;
                self.entries = entries;
            }
            Answer::List(Err(e)) => {
                self.loading = false;
                warn!("saved credentials not listed: {e}");
                self.status = Some((e, true));
            }
            Answer::Used { result: Ok(()), .. } => {
                if let Some((name, _)) = &self.pending {
                    self.status = Some((nuvira_i18n::tf("cred.sent", &[("name", name)]), false));
                }
            }
            Answer::Used { id, result: Err(e) } => {
                warn!(id, "saved credential not sent: {e}");
                let name = self.pending.take().map(|(n, _)| n).unwrap_or_default();
                self.status =
                    Some((nuvira_i18n::tf("cred.not_typed", &[("name", &name), ("reason", &e)]), true));
            }
        }
        self.push();
    }

    /// CredentialState from the agent: the notice for the session window. Also in
    /// the recording's events (name, outcome, error key: nothing else).
    pub fn state(&mut self, name: &str, ok: bool, error: &str) -> String {
        info!(credential = name, ok, error, "saved credential outcome");
        crate::events::credential(name, ok, error);
        self.pending = None;
        let text = state_text(name, ok, error);
        self.status = Some((text.clone(), !ok));
        self.push();
        text
    }

    pub fn window_event(&mut self, event: &WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.ui = None,
            WindowEvent::Resized(_) => {
                if let Some(ui) = &self.ui {
                    let _ = ui.webview.set_bounds(full(&ui.window));
                }
            }
            _ => {}
        }
    }

    /// The page's state.
    fn page_state(&self) -> Value {
        let (status, error) = match &self.status {
            Some((text, error)) => (text.as_str(), *error),
            None => ("", false),
        };
        json!({
            "signedIn": self.signed_in(),
            "usable": self.usable(),
            "allowed": self.available(),
            "connected": self.connected,
            "loaded": self.loaded,
            "loading": self.loading,
            "busy": self.waiting(),
            "status": status,
            "error": error,
            "credentials": self.entries,
        })
    }

    fn push(&self) {
        if let Some(ui) = &self.ui {
            let _ = ui.webview.evaluate_script(&format!("cr.update({})", self.page_state()));
        }
    }
}

fn full(window: &Window) -> Rect {
    let size = window.inner_size().to_logical::<f64>(window.scale_factor());
    Rect {
        position: LogicalPosition::new(0.0, 0.0).into(),
        size: LogicalSize::new(size.width, size.height).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access(token: Option<&str>) -> Access {
        Access {
            server_name: "nuvira.example".into(),
            server: "127.0.0.1:21116".parse().unwrap(),
            ws_url: "wss://nuvira.example/ws".into(),
            transport: TransportMode::Udp,
            fingerprint: [7; 32],
            identity: PathBuf::from("viewer.key"),
            token: token.map(str::to_string),
            session_id: "s-1".into(),
            device_id: "123456789".into(),
        }
    }

    fn worker() -> (UnboundedSender<Cmd>, mpsc::UnboundedReceiver<Cmd>) {
        mpsc::unbounded_channel()
    }

    #[test]
    fn menu_visibility() {
        assert!(visible(true, true, true));
        // No module on the server (or a session on the local network), an agent
        // that cannot type them (macOS, Linux, not the service), switched off.
        assert!(!visible(false, true, true));
        assert!(!visible(true, false, true));
        assert!(!visible(true, true, false));

        let mut c = Credentials::default();
        assert!(!c.available());
        c.access = Some(access(Some("tok")));
        c.connect(true);
        // Until Permissions says so.
        assert!(!c.available());
        c.set_allowed(true);
        assert!(c.available() && c.usable());
        c.set_allowed(false);
        assert!(!c.available());
        // Not signed in: shown, but the window only says how to sign in.
        c.access = Some(access(None));
        c.set_allowed(true);
        assert!(c.available() && !c.usable());
        assert_eq!(c.page_state()["signedIn"], false);
        c.disconnect();
        assert!(!c.usable());
    }

    #[test]
    fn access_needs_the_module() {
        let features = vec!["pro.address_book".to_string(), FEATURE.to_string()];
        let a = Access::for_server(&features, " tok ", |token| Access { token, ..access(None) }).unwrap();
        assert_eq!(a.token.as_deref(), Some("tok"));
        let a = Access::for_server(&features, "", |token| Access { token, ..access(Some("x")) }).unwrap();
        assert!(a.token.is_none());
        assert!(Access::for_server(&["pro.recording".to_string()], "tok", |_| access(None)).is_none());
    }

    #[test]
    fn requests() {
        assert_eq!(
            list_request("123456789"),
            Call::CredentialsFor(pb::CredentialsFor { device_id: "123456789".into() })
        );
        assert_eq!(
            use_request("s-1", "c-9", true, false),
            Call::UseCredential(pb::UseCredential {
                session_id: "s-1".into(),
                credential_id: "c-9".into(),
                with_user: true,
                enter: false,
            })
        );
    }

    #[test]
    fn list_answers() {
        let answer = api_response::Result::Credentials(pb::Credentials {
            credentials: vec![pb::CredentialInfo {
                id: "a".into(),
                name: "Local admin".into(),
                user: ".\\admin".into(),
            }],
        });
        assert_eq!(
            entries(Some(answer)).unwrap(),
            [Entry { id: "a".into(), name: "Local admin".into(), user: ".\\admin".into() }]
        );
        assert!(entries(None).unwrap().is_empty());
        assert!(entries(Some(api_response::Result::Invites(Default::default()))).is_err());
    }

    #[test]
    fn page_messages_send_only_the_id() {
        let _lock = crate::events::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = Credentials { access: Some(access(Some("tok"))), ..Default::default() };
        c.connect(true);
        c.set_allowed(true);
        let (tx, mut rx) = worker();
        c.worker = Some(tx);
        c.answer(Answer::List(Ok(vec![
            Entry { id: "a".into(), name: "Admin".into(), user: "admin".into() },
            Entry { id: "b".into(), name: "PIN".into(), user: String::new() },
        ])));
        // Unknown credential: nothing.
        assert!(!c.message(r#"{"op":"use","id":"zz","with_user":true,"enter":true}"#));
        assert!(rx.try_recv().is_err());
        assert!(c.message(r#"{"op":"use","id":"a","with_user":true,"enter":false}"#));
        assert_eq!(rx.try_recv().unwrap(), Cmd::Use { id: "a".into(), with_user: true, enter: false });
        // One at a time, until the agent answers.
        assert!(!c.message(r#"{"op":"use","id":"b","enter":true}"#));
        // ...or until the request is surely over.
        c.pending = Some(("Admin".into(), Instant::now() - PENDING_FOR));
        assert!(c.message(r#"{"op":"use","id":"a","enter":true}"#));
        assert_eq!(rx.try_recv().unwrap(), Cmd::Use { id: "a".into(), with_user: false, enter: true });
        c.state("Admin", true, "");
        // Password only: the user name is not asked for.
        assert!(c.message(r#"{"op":"use","id":"b","with_user":true}"#));
        assert_eq!(rx.try_recv().unwrap(), Cmd::Use { id: "b".into(), with_user: false, enter: true });
        // The server refused: free again, with the reason.
        c.answer(Answer::Used { id: "b".into(), result: Err("not allowed".into()) });
        assert!(c.pending.is_none());
        assert_eq!(c.page_state()["error"], true);
        // Not signed in: nothing goes out.
        c.access = Some(access(None));
        assert!(!c.message(r#"{"op":"use","id":"a","enter":true}"#));
    }

    #[test]
    fn credential_state() {
        let _lock = crate::events::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::events::set_on(true);
        let mut c = Credentials { pending: Some(("Admin".into(), Instant::now())), ..Default::default() };
        let ok = c.state("Admin", true, "");
        assert!(ok.contains("Admin") && !ok.contains("cred."), "{ok}");
        assert!(c.pending.is_none());
        let refused = c.state("Admin", false, "@agent.credential_failed: access denied");
        assert!(refused.contains("Admin") && refused.ends_with(": access denied"), "{refused}");
        assert!(!refused.contains("cred."), "{refused}");
        assert_eq!(c.page_state()["error"], true);
        let events = crate::events::take();
        crate::events::set_on(false);
        let jsons: Vec<&str> = events.iter().map(|e| e.json.as_str()).collect();
        assert_eq!(
            jsons,
            [
                r#"{"k":"credential","n":"Admin","ok":true}"#,
                r#"{"k":"credential","n":"Admin","ok":false,"e":"agent.credential_failed"}"#,
            ]
        );
    }

    #[test]
    fn reasons() {
        // A key of this program translated, with its detail.
        assert_eq!(reason("@credentials.rate"), nuvira_i18n::t("credentials.rate"));
        assert_eq!(reason("@credentials.rate: 5"), format!("{}: 5", nuvira_i18n::t("credentials.rate")));
        // Unknown keys and texts as they are.
        assert_eq!(reason("@nobody.knows"), "@nobody.knows");
        assert_eq!(reason(" disk full "), "disk full");
    }
}
