//! The Tools window (system tools, agents with `Hello.system_tools`): processes,
//! services and logs of the remote computer (`tools.html`), with buttons opening
//! the terminal and the file manager windows. Opened from the toolbar in a
//! screen session, or as the whole session without the screen (`--no-screen`).
//!
//! The window has a stream of its own to the agent (`net::SysCmd`, a new one at
//! every connection). The page numbers its requests and sends them as JSON
//! (`{"op": "request", "id": 3, "req": {"processes": {}}}`), which reach the event
//! loop as [`NetEvent::ToolsPage`]; this turns them into `SystemRequest`s and the
//! agent's `SystemAnswer`s back into JSON for `tools.answer(...)`, with the errors
//! ("@key[: detail]") translated.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use nuvira_proto::v1::{
    LogQuery, ProcessEnd, ProcessListRequest, ServiceAction, ServiceListRequest, SystemAnswer, SystemRequest,
    system_answer, system_request,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{Rect, WebContext, WebView, WebViewBuilder};

use crate::net::{NetEvent, SysCmd};

const HTML: &str = include_str!("tools.html");

/// Entries of the logs asked for at most (the agent's limit too).
const MAX_LOG_ENTRIES: u32 = 1000;

struct Ui {
    window: Arc<Window>,
    webview: WebView,
    _context: WebContext,
}

/// What the page asks of the rest of the viewer.
#[derive(Debug, PartialEq, Eq)]
pub enum Wanted {
    Terminal,
    FileManager,
}

/// What the page shows besides the lists (`tools.state(...)`).
#[derive(Default)]
struct Offer {
    agent: String,
    /// The remote computer runs Windows: services have a start type to change.
    windows: bool,
    terminal: bool,
    files: bool,
    /// The person at the remote computer did not switch the tools off.
    allowed: bool,
}

#[derive(Default)]
pub struct Tools {
    ui: Option<Ui>,
    /// Towards the network, once connected to an agent that has the tools.
    link: Option<UnboundedSender<SysCmd>>,
    /// The window's stream on the agent (0: none yet).
    stream: u32,
    next_stream: u32,
    offer: Offer,
    /// Actions asked on the current stream, by request id, for the recording's
    /// events once the agent says they were done.
    actions: std::collections::HashMap<u32, system_request::Req>,
    /// Names of the processes of the last list, by PID.
    process_names: std::collections::HashMap<u32, String>,
}

impl Tools {
    pub fn owns(&self, id: WindowId) -> bool {
        self.ui.as_ref().is_some_and(|ui| ui.window.id() == id)
    }

    pub fn is_open(&self) -> bool {
        self.ui.is_some()
    }

    pub fn set_agent(&mut self, agent: &str) {
        self.offer.agent = agent.to_string();
        if let Some(ui) = &self.ui {
            ui.window.set_title(&nuvira_i18n::tf("tools.title", &[("agent", agent)]));
        }
        self.push(false);
    }

    /// What the session offers now (at the connection and when Permissions change).
    pub fn set_offer(&mut self, windows: bool, terminal: bool, files: bool, allowed: bool) {
        self.offer.windows = windows;
        self.offer.terminal = terminal;
        self.offer.files = files;
        self.offer.allowed = allowed;
        // Switched on again at the remote computer: the agent closed the stream when
        // it went off, a new one starts.
        if allowed && self.stream == 0 && self.link.is_some() && self.ui.is_some() {
            self.start();
        } else {
            self.push(false);
        }
    }

    /// The session is connected to an agent with the tools: an open window gets
    /// its stream (a new one after a reconnection).
    pub fn connect(&mut self, link: UnboundedSender<SysCmd>) {
        self.link = Some(link);
        self.stream = 0;
        if self.ui.is_some() {
            self.start();
        }
    }

    /// The session's links are gone (it ended, or it connects again).
    pub fn disconnect(&mut self) {
        self.link = None;
        self.stream = 0;
        self.push(false);
    }

    fn start(&mut self) {
        let Some(link) = &self.link else { return };
        self.next_stream += 1;
        self.stream = self.next_stream;
        self.actions.clear();
        let _ = link.send(SysCmd::Open { id: self.stream });
        self.push(true);
    }

    /// Opens the window, or brings it to the front. In a screen session it belongs
    /// to the session window (`owner`), as the file manager.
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
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut attrs = crate::window_attributes()
            .with_title(nuvira_i18n::tf("tools.title", &[("agent", &self.offer.agent)]))
            .with_inner_size(winit::dpi::LogicalSize::new(1060.0, 680.0));
        #[cfg(not(windows))]
        let _ = owner;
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
        let window = Arc::new(event_loop.create_window(attrs).context("tools window")?);
        let data_dir =
            std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("nuvira").join("WebView2"));
        let mut context = WebContext::new(data_dir);
        let webview = crate::toolbar::retry_in_use(|| {
            let proxy = proxy.clone();
            WebViewBuilder::new_with_web_context(&mut context)
                .with_html(HTML)
                .with_background_color((0x16, 0x1b, 0x20, 0xff))
                .with_bounds(full(&window))
                .with_initialization_script(crate::toolbar::init_script())
                .with_ipc_handler(move |request| {
                    let _ = proxy.send_event(NetEvent::ToolsPage(request.body().clone()));
                })
                .build_as_child(&window)
        })
        .context("tools WebView")?;
        let _ = webview.focus();
        window.focus_window();
        info!("tools window opened");
        self.ui = Some(Ui { window, webview, _context: context });
        if self.link.is_some() {
            self.start();
        }
        Ok(())
    }

    /// Message from the page; what it wants of the viewer (terminal, file manager).
    pub fn message(&mut self, body: &str, proxy: &EventLoopProxy<NetEvent>) -> Option<Wanted> {
        let msg = serde_json::from_str::<Value>(body).ok()?;
        match msg["op"].as_str()? {
            "ready" => self.push(self.stream != 0),
            "terminal" => return Some(Wanted::Terminal),
            "files" => return Some(Wanted::FileManager),
            "request" => {
                let id = u32::try_from(msg["id"].as_u64()?).ok()?;
                let Some(request) = request_from_json(id, &msg["req"]) else {
                    warn!(?msg, "tools: request not understood");
                    return None;
                };
                if let (Some(link), true) = (&self.link, self.stream != 0) {
                    if let Some(
                        action @ (system_request::Req::EndProcess(_) | system_request::Req::ServiceAction(_)),
                    ) = &request.req
                    {
                        self.actions.insert(request.id, action.clone());
                    }
                    let _ = link.send(SysCmd::Request { id: self.stream, request });
                }
            }
            "export" => {
                let name = msg["name"].as_str().unwrap_or("logs.txt").to_string();
                let text = msg["text"].as_str().unwrap_or_default().to_string();
                export(name, text, proxy.clone());
            }
            _ => {}
        }
        None
    }

    /// Answer of the agent on the stream `id` (an older stream's are dropped).
    pub fn answer(&mut self, id: u32, answer: SystemAnswer) {
        if id != self.stream {
            return;
        }
        self.record(&answer);
        self.script(&format!("tools.answer({})", answer_json(&answer)));
    }

    /// What the recording keeps of an answer: a process ended, a service changed
    /// (only when the agent did it).
    fn record(&mut self, answer: &SystemAnswer) {
        use system_answer::Answer;
        if let Some(Answer::Processes(list)) = &answer.answer {
            self.process_names = list.processes.iter().map(|p| (p.pid, p.name.clone())).collect();
        }
        let Some(action) = self.actions.remove(&answer.id) else { return };
        if !answer.error.is_empty() {
            return;
        }
        match action {
            system_request::Req::EndProcess(end) => {
                let name = self.process_names.get(&end.pid).map_or("", String::as_str);
                crate::events::process_ended(name, end.pid);
            }
            system_request::Req::ServiceAction(a) => crate::events::service(&a.name, &a.action, &a.start),
            _ => {}
        }
    }

    /// The stream `id` ended: the agent closed it, or the session broke.
    pub fn closed(&mut self, id: u32, error: &str) {
        if id != self.stream || self.stream == 0 {
            return;
        }
        info!(id, error, "system tools stream ended");
        self.stream = 0;
        // Switched off at the remote computer: the page says that instead.
        if !self.offer.allowed && error.is_empty() {
            self.push(false);
            return;
        }
        let text = match error.is_empty() {
            true => nuvira_i18n::t("tools.ended"),
            false => nuvira_i18n::tf("tools.failed", &[("reason", &error_text(error))]),
        };
        self.script(&format!("tools.closed({})", crate::toolbar::js_string(&text)));
    }

    /// The session ended (the window stays open with the reason).
    pub fn session_closed(&mut self, text: &str) {
        self.stream = 0;
        self.link = None;
        self.script(&format!("tools.closed({})", crate::toolbar::js_string(text)));
    }

    /// A message while not connected (connecting, waiting for the confirmation...).
    pub fn status(&self, text: &str) {
        let state = json!({ "status": text });
        self.script(&format!("tools.state({state})"));
    }

    /// The export was written (or not).
    pub fn saved(&self, result: Result<PathBuf, String>) {
        let (text, bad) = match result {
            Ok(path) => (nuvira_i18n::tf("tools.saved", &[("path", &path.display().to_string())]), false),
            Err(e) if e.is_empty() => return,
            Err(e) => (nuvira_i18n::tf("tools.save_failed", &[("reason", &e)]), true),
        };
        self.script(&format!("tools.saved({}, {bad})", crate::toolbar::js_string(&text)));
    }

    /// `true` when the window closed.
    pub fn window_event(&mut self, event: &WindowEvent) -> bool {
        match event {
            WindowEvent::CloseRequested => {
                if let (Some(link), true) = (&self.link, self.stream != 0) {
                    let _ = link.send(SysCmd::Close { id: self.stream });
                }
                self.stream = 0;
                self.ui = None;
                info!("tools window closed");
                return true;
            }
            WindowEvent::Resized(_) => {
                if let Some(ui) = &self.ui {
                    let _ = ui.webview.set_bounds(full(&ui.window));
                }
            }
            WindowEvent::Focused(true) => {
                if let Some(ui) = &self.ui {
                    let _ = ui.webview.focus();
                }
            }
            _ => {}
        }
        false
    }

    /// The state for the page; `stream`: a new stream started (pending requests are gone).
    fn push(&self, stream: bool) {
        let o = &self.offer;
        let state = json!({
            "agent": o.agent,
            "connected": self.stream != 0,
            "windows": o.windows,
            "terminal": o.terminal,
            "files": o.files,
            "allowed": o.allowed,
            "stream": stream,
        });
        self.script(&format!("tools.state({state})"));
    }

    fn script(&self, js: &str) {
        if let Some(ui) = &self.ui {
            let _ = ui.webview.evaluate_script(js);
        }
    }
}

/// Saves an export of the page in a file chosen by the user (the dialog on a thread
/// of its own, not to block the session); the outcome comes back as `ToolsSaved`.
fn export(name: String, text: String, proxy: EventLoopProxy<NetEvent>) {
    std::thread::spawn(move || {
        let target = rfd::FileDialog::new()
            .set_title(nuvira_i18n::t("tools.l_export"))
            .set_file_name(&name)
            .add_filter("Text", &["txt"])
            .save_file();
        let result = match target {
            None => Err(String::new()),
            Some(path) => std::fs::write(&path, text.as_bytes()).map(|()| path).map_err(|e| e.to_string()),
        };
        let _ = proxy.send_event(NetEvent::ToolsSaved(result));
    });
}

/// The page's request (`{"processes": {}}`, `{"end_process": {...}}`...) as a `SystemRequest`.
fn request_from_json(id: u32, req: &Value) -> Option<SystemRequest> {
    use system_request::Req;
    let text = |v: &Value, key: &str| v[key].as_str().unwrap_or_default().to_string();
    let number = |v: &Value, key: &str| v[key].as_u64().unwrap_or(0);
    let req = if req.get("processes").is_some() {
        Req::Processes(ProcessListRequest {})
    } else if let Some(end) = req.get("end_process") {
        Req::EndProcess(ProcessEnd {
            pid: u32::try_from(number(end, "pid")).ok().filter(|p| *p != 0)?,
            started: end["started"].as_i64().unwrap_or(0),
            force: end["force"].as_bool().unwrap_or(false),
        })
    } else if req.get("services").is_some() {
        Req::Services(ServiceListRequest {})
    } else if let Some(action) = req.get("service_action") {
        let a = ServiceAction {
            name: text(action, "name"),
            scope: text(action, "scope"),
            action: text(action, "action"),
            start: text(action, "start"),
        };
        if a.name.is_empty() || !["start", "stop", "restart", "set_start"].contains(&a.action.as_str()) {
            return None;
        }
        Req::ServiceAction(a)
    } else {
        let logs = req.get("logs")?;
        Req::Logs(LogQuery {
            source: text(logs, "source"),
            level: number(logs, "level").min(2) as u32,
            since: logs["since"].as_i64().unwrap_or(0).max(0),
            text: text(logs, "text"),
            limit: (number(logs, "limit") as u32).min(MAX_LOG_ENTRIES),
        })
    };
    Some(SystemRequest { id, req: Some(req) })
}

/// The agent's answer for the page, the error translated.
fn answer_json(answer: &SystemAnswer) -> Value {
    use system_answer::Answer;
    let mut out = json!({
        "id": answer.id,
        "error": if answer.error.is_empty() { String::new() } else { error_text(&answer.error) },
    });
    match &answer.answer {
        Some(Answer::Processes(list)) => {
            let processes: Vec<Value> = list
                .processes
                .iter()
                .map(|p| {
                    json!({
                        "pid": p.pid, "parent": p.parent, "name": p.name, "user": p.user,
                        // NaN or infinite from a broken agent would not be JSON.
                        "cpu": if p.cpu.is_finite() { p.cpu.max(0.0) } else { 0.0 },
                        "memory": p.memory, "started": p.started, "command": p.command,
                        "path": p.path, "can_end": p.can_end,
                    })
                })
                .collect();
            out["processes"] = json!({
                "processes": processes, "cpus": list.cpus,
                "memory_total": list.memory_total, "memory_used": list.memory_used,
            });
        }
        Some(Answer::Services(list)) => {
            let services: Vec<Value> = list
                .services
                .iter()
                .map(|s| {
                    json!({
                        "name": s.name, "display_name": s.display_name, "description": s.description,
                        "state": known(&s.state, &["running", "stopped", "starting", "stopping", "failed"]),
                        "start": known(&s.start, &["auto", "delayed", "manual", "disabled"]),
                        "scope": if s.scope == "user" { "user" } else { "system" },
                        "can_change": s.can_change, "pid": s.pid,
                    })
                })
                .collect();
            out["services"] = json!({ "services": services });
        }
        Some(Answer::Logs(logs)) => {
            let entries: Vec<Value> = logs
                .entries
                .iter()
                .map(|e| {
                    json!({
                        "time_ms": e.time_ms, "level": e.level.clamp(1, 4), "source": e.source,
                        "event_id": e.event_id, "message": e.message,
                    })
                })
                .collect();
            out["logs"] = json!({ "entries": entries, "sources": logs.sources, "truncated": logs.truncated });
        }
        None => {}
    }
    out
}

/// One of the values the page knows (it has a text for each), else "unknown" / "".
fn known(value: &str, values: &[&str]) -> String {
    match values.contains(&value) {
        true => value.to_string(),
        false if values.contains(&"running") => "unknown".into(),
        false => String::new(),
    }
}

/// An error of the agent: "@key" or "@key: detail" translated (the detail in
/// `{detail}`, or after the text when the text has no place for it), anything
/// else as it is.
pub(crate) fn error_text(error: &str) -> String {
    let Some(rest) = error.strip_prefix('@') else { return error.to_string() };
    let (key, detail) = match rest.split_once(':') {
        Some((key, detail)) => (key.trim(), detail.trim()),
        None => (rest.trim(), ""),
    };
    let text = nuvira_i18n::t(key);
    if text == key {
        // Not a key this viewer knows (a newer agent): as it came.
        return error.to_string();
    }
    match (text.contains("{detail}"), detail.is_empty()) {
        (true, _) => text.replace("{detail}", detail),
        (false, true) => text,
        (false, false) => format!("{text} ({detail})"),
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
    use nuvira_proto::v1::{LogEntries, LogEntry, ProcessInfo, ProcessList, ServiceInfo, ServiceList};

    #[test]
    fn requests_of_the_page() {
        use system_request::Req;
        let req = |v: Value| request_from_json(7, &v).and_then(|r| r.req);
        assert_eq!(req(json!({"processes": {}})), Some(Req::Processes(ProcessListRequest {})));
        assert_eq!(
            req(json!({"end_process": {"pid": 42, "started": 1700000000, "force": true}})),
            Some(Req::EndProcess(ProcessEnd { pid: 42, started: 1_700_000_000, force: true }))
        );
        assert_eq!(req(json!({"end_process": {"pid": 0}})), None, "no process 0");
        assert_eq!(req(json!({"services": {}})), Some(Req::Services(ServiceListRequest {})));
        assert_eq!(
            req(
                json!({"service_action": {"name": "Spooler", "scope": "system", "action": "set_start", "start": "manual"}})
            ),
            Some(Req::ServiceAction(ServiceAction {
                name: "Spooler".into(),
                scope: "system".into(),
                action: "set_start".into(),
                start: "manual".into()
            }))
        );
        assert_eq!(req(json!({"service_action": {"name": "x", "action": "delete"}})), None);
        assert_eq!(req(json!({"service_action": {"name": "", "action": "stop"}})), None);
        let Some(Req::Logs(q)) =
            req(json!({"logs": {"source": "System", "level": 9, "since": -5, "limit": 50000}}))
        else {
            panic!("a log query")
        };
        assert_eq!((q.source.as_str(), q.level, q.since, q.limit), ("System", 2, 0, MAX_LOG_ENTRIES));
        assert_eq!(req(json!({"format_disk": {}})), None);
        assert_eq!(request_from_json(7, &json!({"services": {}})).map(|r| r.id), Some(7));
    }

    #[test]
    fn answers_for_the_page() {
        let processes = SystemAnswer {
            id: 3,
            error: String::new(),
            answer: Some(system_answer::Answer::Processes(ProcessList {
                processes: vec![ProcessInfo {
                    pid: 10,
                    name: "a.exe".into(),
                    cpu: f32::NAN,
                    memory: 5_000_000_000,
                    can_end: true,
                    ..Default::default()
                }],
                cpus: 8,
                memory_total: 16,
                memory_used: 9,
            })),
        };
        let v = answer_json(&processes);
        assert_eq!(v["id"], 3);
        assert_eq!(v["processes"]["processes"][0]["cpu"], 0.0);
        assert_eq!(v["processes"]["processes"][0]["memory"], 5_000_000_000u64);
        assert_eq!(v["processes"]["cpus"], 8);
        assert_eq!(
            (v["processes"]["memory_total"].as_u64(), v["processes"]["memory_used"].as_u64()),
            (Some(16), Some(9))
        );

        let services = SystemAnswer {
            id: 4,
            error: String::new(),
            answer: Some(system_answer::Answer::Services(ServiceList {
                services: vec![ServiceInfo {
                    name: "x".into(),
                    state: "weird".into(),
                    start: "boot".into(),
                    scope: "".into(),
                    ..Default::default()
                }],
            })),
        };
        let s = &answer_json(&services)["services"]["services"][0];
        assert_eq!(
            (s["state"].as_str(), s["start"].as_str(), s["scope"].as_str()),
            (Some("unknown"), Some(""), Some("system"))
        );

        let logs = SystemAnswer {
            id: 5,
            error: String::new(),
            answer: Some(system_answer::Answer::Logs(LogEntries {
                entries: vec![LogEntry {
                    time_ms: 1,
                    level: 0,
                    source: "s".into(),
                    event_id: 41,
                    message: "m".into(),
                }],
                sources: vec!["System".into()],
                truncated: true,
            })),
        };
        let l = answer_json(&logs);
        assert_eq!(l["logs"]["entries"][0]["level"], 1);
        assert_eq!(l["logs"]["truncated"], true);
        assert_eq!(l["logs"]["sources"][0], "System");
    }

    #[test]
    fn errors_are_translated() {
        let denied = nuvira_i18n::t("system.denied");
        assert_ne!(denied, "system.denied", "the key exists");
        assert_eq!(error_text("@system.denied"), denied);
        assert_eq!(error_text("@system.denied: access is denied"), format!("{denied} (access is denied)"));
        let failed = error_text("@system.failed: disk full");
        assert!(failed.contains("disk full") && !failed.contains("{detail}"), "{failed}");
        assert_eq!(error_text("@not.a.key: x"), "@not.a.key: x");
        assert_eq!(error_text("plain text"), "plain text");
        let answer = SystemAnswer { id: 1, error: "@system.not_found".into(), answer: None };
        assert_eq!(answer_json(&answer)["error"], nuvira_i18n::t("system.not_found"));
    }
}
