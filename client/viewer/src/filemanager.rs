//! File manager: a second window with this PC on the left and the remote one on
//! the right (`filemanager.html`). Remote folders are listed by the agent
//! (`FsRequest`), files go both ways on their own streams, and an interrupted
//! transfer can be resumed from where it stopped (the `.part` left on the
//! receiving side).
//!
//! The page sends JSON messages (`{"op": "list", ...}`), which reach the event loop
//! as [`NetEvent::FileManager`]; the state goes back with `fm.update({...})`.
//!
//! Drag and drop: rows dragged from one pane to the other are sent or downloaded
//! (the page does it with the pointer, no system drag); files and folders dropped
//! from the system's file manager onto the window go to the remote folder shown
//! (the WebView's drop handler, then `fm.update({os_drag})`). Folders travel with
//! their subfolders: one transfer per file, the agent creating the folders
//! (`FileChunk.create_dir`); empty folders are not created.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use nuvira_proto::v1::control_message::Msg;
use nuvira_proto::v1::{FsDownload, FsEntry, FsRequest, FsResponse, FsUploadOffset, fs_request};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};
use wry::{Rect, WebContext, WebView, WebViewBuilder};

use crate::net::{Downloads, NetEvent, Outgoing, part_path};

const HTML: &str = include_str!("filemanager.html");

/// Channels of the session, set once connected.
pub struct Link {
    pub control: UnboundedSender<Msg>,
    pub files: UnboundedSender<Outgoing>,
    pub downloads: Downloads,
}

#[derive(Debug, Clone, Serialize)]
struct Transfer {
    id: u32,
    upload: bool,
    name: String,
    /// Local file: the one sent, or the one being written.
    local: PathBuf,
    /// Remote side: destination folder (upload) or file (download).
    remote: String,
    done: u64,
    total: u64,
    /// "running", "done", "failed".
    state: &'static str,
    /// Final path, or the reason of the failure.
    message: String,
    /// Upload into a folder the agent creates if missing (part of a folder).
    #[serde(skip)]
    create_dir: bool,
}

/// What an answer of the agent is for.
enum Pending {
    List,
    UploadOffset(u32),
    Download(u32),
    /// Listing of a remote folder downloaded with its subfolders, into the local
    /// folder given (already created); `resume` continues the files' `.part`.
    Walk { local: PathBuf, resume: bool },
    /// `--download`: listing of a remote path that is a file or a folder; a
    /// folder lists, a file does not.
    Probe {
        remote: String,
        dir: PathBuf,
        resume: bool,
    },
}

/// Files of one dropped or selected folder sent at most (a whole drive is not).
const MAX_FOLDER_FILES: usize = 10_000;

struct Ui {
    window: Arc<Window>,
    webview: WebView,
    _context: WebContext,
}

#[derive(Default)]
pub struct FileManager {
    ui: Option<Ui>,
    link: Option<Link>,
    next_id: u32,
    pending: HashMap<u32, Pending>,
    transfers: Vec<Transfer>,
    /// Folders of a download that could not be listed (their files are missing).
    unlisted: usize,
}

impl FileManager {
    pub fn connect(&mut self, link: Link) {
        self.link = Some(link);
    }

    pub fn owns(&self, id: WindowId) -> bool {
        self.ui.as_ref().is_some_and(|ui| ui.window.id() == id)
    }

    pub fn is_open(&self) -> bool {
        self.ui.is_some()
    }

    /// Opens the window, or brings it to the front. It belongs to the session window
    /// (`owner`): it stays above it, also in full screen, and closes with it. `title`
    /// names the remote computer as the other windows do (docs/17-address-book.md).
    pub fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<NetEvent>,
        owner: Option<&Window>,
        title: &str,
    ) -> Result<()> {
        if let Some(ui) = &self.ui {
            ui.window.focus_window();
            return Ok(());
        }
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut attrs = crate::window_attributes()
            .with_title(title)
            .with_inner_size(winit::dpi::LogicalSize::new(1000.0, 640.0));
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
            tracing::info!(owner = ?hwnd, "opening the file manager");
            if let Some(hwnd) = hwnd {
                use winit::platform::windows::WindowAttributesExtWindows;
                attrs = attrs.with_owner_window(hwnd);
            }
        }
        let window = Arc::new(event_loop.create_window(attrs).context("file manager window")?);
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
                // WebKitGTK: rows dragged through GTK's events (see `gtk_row_drag`).
                .with_initialization_script(if cfg!(target_os = "linux") {
                    "window.NUVIRA_GTK_DRAG = true;"
                } else {
                    ""
                })
                .with_ipc_handler({
                    let proxy = proxy.clone();
                    move |request| {
                        let _ = proxy.send_event(NetEvent::FileManager(request.body().clone()));
                    }
                })
                .with_drag_drop_handler(move |event| {
                    let (kind, paths, position) = match event {
                        wry::DragDropEvent::Enter { paths, position } => ("enter", paths, position),
                        wry::DragDropEvent::Over { position } => ("over", Vec::new(), position),
                        wry::DragDropEvent::Drop { paths, position } => ("drop", paths, position),
                        wry::DragDropEvent::Leave => ("leave", Vec::new(), (0, 0)),
                        _ => return false,
                    };
                    let paths: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                    // Positions are physical pixels on Windows, logical elsewhere.
                    let body = json!({ "op": "os_drag", "kind": kind, "paths": paths,
                        "x": position.0, "y": position.1, "physical": cfg!(windows) });
                    let _ = proxy.send_event(NetEvent::FileManager(body.to_string()));
                    true
                })
                .build_as_child(&window)
        })
        .context("file manager WebView")?;
        #[cfg(target_os = "linux")]
        gtk_row_drag(&webview);
        window.focus_window();
        self.ui = Some(Ui { window, webview, _context: context });
        Ok(())
    }

    pub fn window_event(&mut self, event: &WindowEvent) {
        // Linux (X11): the drag can reach the window (XdndAware, winit) rather than the
        // WebKitGTK view embedded in it; winit tells no position: the remote folder shown.
        #[cfg(target_os = "linux")]
        {
            let os_drag = |kind: &str, path: Option<&PathBuf>| {
                let paths: Vec<String> = path.iter().map(|p| p.to_string_lossy().into_owned()).collect();
                json!({ "op": "os_drag", "kind": kind, "paths": paths, "x": -1, "y": -1 }).to_string()
            };
            match event {
                WindowEvent::HoveredFile(path) => self.message(&os_drag("enter", Some(path))),
                WindowEvent::HoveredFileCancelled => self.message(&os_drag("leave", None)),
                WindowEvent::DroppedFile(path) => self.message(&os_drag("drop", Some(path))),
                _ => {}
            }
        }
        match event {
            WindowEvent::CloseRequested => self.ui = None,
            WindowEvent::Resized(_) => {
                if let Some(ui) = &self.ui {
                    crate::toolbar::place(&ui.webview, full(&ui.window));
                }
            }
            _ => {}
        }
    }

    /// Message from the page.
    pub fn message(&mut self, body: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(body) else { return };
        let text = |key: &str| msg[key].as_str().unwrap_or_default().to_string();
        match msg["op"].as_str() {
            // The page is ready: current transfers (after a reopening).
            Some("ready") => self.push_transfers(),
            // From the drop handler: handed to the page, which knows the panes.
            Some("os_drag") => {
                if msg["kind"] != "over" {
                    info!("files dragged from the system: {} {}", msg["kind"], msg["paths"]);
                }
                self.push(&json!({ "os_drag": msg }));
            }
            Some("list") if msg["side"] == "local" => {
                let path = text("path");
                let update = match list_local(&path) {
                    Ok(entries) => json!({ "local": { "path": path, "entries": entries } }),
                    Err(e) => json!({ "local": { "path": path, "error": format!("{e:#}") } }),
                };
                self.push(&update);
            }
            Some("list") => {
                let path = text("path");
                self.request(fs_request::Op::List(path), Pending::List);
            }
            Some("upload") => {
                let local = PathBuf::from(text("local"));
                self.upload(local, text("dir"), false);
            }
            Some("download") if msg["is_dir"].as_bool() == Some(true) => {
                self.download_folder(text("remote"), PathBuf::from(text("dir")));
            }
            Some("download") => {
                let size = msg["size"].as_u64().unwrap_or(0);
                self.download(text("remote"), Some(size), PathBuf::from(text("dir")), false);
            }
            Some("resume") => {
                let id = msg["id"].as_u64().unwrap_or(0) as u32;
                if let Some(pos) = self.transfers.iter().position(|t| t.id == id && t.state == "failed") {
                    let old = self.transfers.remove(pos);
                    if old.upload {
                        self.upload_file(old.local, old.remote, true, old.create_dir);
                    } else {
                        // Into the same file, whose `.part` is there. A failed transfer's
                        // total of 0 may be an unknown size.
                        self.download_to(old.remote, (old.total > 0).then_some(old.total), old.local, true);
                    }
                }
            }
            Some("clear") => {
                self.transfers.retain(|t| t.state == "running");
                self.push_transfers();
            }
            _ => {}
        }
    }

    /// Sends `local` into the remote folder `dir`; with `resume` it continues what an
    /// earlier attempt left there. A folder goes with its files and subfolders.
    pub fn upload(&mut self, local: PathBuf, dir: String, resume: bool) {
        if !local.is_dir() {
            self.upload_file(local, dir, resume, false);
            return;
        }
        let Some(base) = local.parent().map(Path::to_path_buf) else { return };
        let mut files = Vec::new();
        let complete = walk(&local, &mut files, MAX_FOLDER_FILES);
        info!("upload of the folder {} ({} files) to {dir}", local.display(), files.len());
        if !complete {
            warn!("folder {}: more than {MAX_FOLDER_FILES} files, the rest not sent", local.display());
            let limit = MAX_FOLDER_FILES.to_string();
            self.push(&json!({ "notice": nuvira_i18n::tf("fm.too_many", &[("n", limit.as_str())]) }));
        }
        for file in files {
            let rel = file.parent().and_then(|p| p.strip_prefix(&base).ok()).map(Path::to_path_buf);
            let parts: Vec<String> = rel
                .iter()
                .flat_map(|r| r.components())
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            let target = remote_join(&dir, &parts);
            self.upload_file(file, target, false, true);
        }
    }

    fn upload_file(&mut self, local: PathBuf, dir: String, resume: bool, create_dir: bool) {
        let id = self.next();
        let total = std::fs::metadata(&local).map(|m| m.len()).unwrap_or(0);
        let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        info!("upload {} to {dir} (resume: {resume})", local.display());
        self.transfers.push(Transfer {
            id,
            upload: true,
            name: name.clone(),
            local: local.clone(),
            remote: dir.clone(),
            done: 0,
            total,
            state: "running",
            message: String::new(),
            create_dir,
        });
        if resume {
            self.request_as(
                id,
                fs_request::Op::UploadOffset(FsUploadOffset { dir, name }),
                Pending::UploadOffset(id),
            );
        } else {
            self.start_upload(id, 0);
        }
        self.push_transfers();
    }

    fn start_upload(&mut self, id: u32, offset: u64) {
        let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) else { return };
        t.done = offset;
        let outgoing = Outgoing::Upload {
            id,
            local: t.local.clone(),
            dir: t.remote.clone(),
            offset,
            create_dir: t.create_dir,
        };
        if let Some(link) = &self.link {
            let _ = link.files.send(outgoing);
        }
    }

    /// Downloads the remote file `remote` into the local folder `dir`; with `resume` it
    /// continues the `.part` an earlier attempt left there. `size` is the file's size
    /// when known (a folder's listing gives it; a single file asked for by path does
    /// not: there 0 would also mean "unknown").
    pub fn download(&mut self, remote: String, size: Option<u64>, dir: PathBuf, resume: bool) {
        let name = safe_local_name(remote_name(&remote));
        // Two remote names can become the same local one ("a:b" and "a?b"): never two
        // files written into the same `.part`.
        let taken = |name: &str| {
            self.transfers.iter().any(|t| {
                !t.upload
                    && t.state != "failed"
                    && t.name.eq_ignore_ascii_case(name)
                    && t.remote != remote
                    && t.local.parent() == Some(&dir)
            })
        };
        let name = match taken(&name) {
            false => name,
            true => (1..).map(|n| numbered(&name, n)).find(|n| !taken(n)).expect("a free name"),
        };
        self.download_to(remote, size, dir.join(name), resume);
    }

    /// Downloads the remote file `remote` as `local` (see [`Self::download`]).
    fn download_to(&mut self, remote: String, size: Option<u64>, local: PathBuf, resume: bool) {
        let total = size.unwrap_or(0);
        let id = self.next();
        let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let offset =
            if resume { std::fs::metadata(part_path(&local)).map(|m| m.len()).unwrap_or(0) } else { 0 };
        // Resuming a folder: a file the interrupted download had finished (no
        // `.part`, the same size) is already there; downloading it again made a
        // second copy, "name (1).ext". An empty file too, when its size is known.
        if resume && offset == 0 && already_complete(&local, size) {
            info!("download {remote}: {} already complete", local.display());
            self.transfers.push(Transfer {
                id,
                upload: false,
                name,
                local,
                remote,
                done: total,
                total,
                state: "done",
                message: String::new(),
                create_dir: false,
            });
            self.push_transfers();
            return;
        }
        info!("download {remote} to {} (from {offset})", local.display());
        self.transfers.push(Transfer {
            id,
            upload: false,
            name,
            local: local.clone(),
            remote: remote.clone(),
            done: offset,
            total,
            state: "running",
            message: String::new(),
            create_dir: false,
        });
        if let Some(link) = &self.link {
            link.downloads.lock().expect("downloads").insert(id, local);
        }
        self.request_as(
            id,
            fs_request::Op::Download(FsDownload { path: remote, offset }),
            Pending::Download(id),
        );
        self.push_transfers();
    }

    /// Downloads the remote folder `remote` with its files and subfolders into a
    /// folder of the same name in `dir`.
    fn download_folder(&mut self, remote: String, dir: PathBuf) {
        info!("download of the folder {remote} into {}", dir.display());
        let local = dir.join(local_folder_name(&remote));
        self.walk_remote(remote, local, false);
    }

    /// `--download`: the remote `remote`, a file or a folder with everything in it,
    /// into `dir`, as the file manager downloads them. Which of the two it is, the
    /// agent's listing tells (before, a folder was asked for as a file: an empty
    /// `.part` and "interrupted at 0 bytes").
    pub fn download_path(&mut self, remote: String, dir: PathBuf, resume: bool) {
        self.request(fs_request::Op::List(remote.clone()), Pending::Probe { remote, dir, resume });
    }

    /// The entries of a remote folder listed for a download, into `local`.
    fn download_entries(&mut self, entries: Vec<FsEntry>, local: PathBuf, resume: bool) {
        for e in entries {
            if e.dir {
                self.walk_remote(e.path, local.join(safe_local_name(&e.name)), resume);
            } else {
                self.download(e.path, Some(e.size), local.clone(), resume);
            }
        }
    }

    fn walk_remote(&mut self, remote: String, local: PathBuf, resume: bool) {
        if let Err(e) = std::fs::create_dir_all(&local) {
            warn!("creating {}: {e}", local.display());
            self.push(&json!({ "notice": format!("{}: {e}", local.display()) }));
            return;
        }
        self.request(fs_request::Op::List(remote), Pending::Walk { local, resume });
    }

    /// Answer of the agent.
    pub fn response(&mut self, answer: FsResponse) {
        let Some(pending) = self.pending.remove(&answer.id) else { return };
        let error = (!answer.error.is_empty()).then(|| nuvira_i18n::message(&answer.error));
        match pending {
            Pending::List => {
                let update = match error {
                    Some(error) => json!({ "remote": { "path": answer.path, "error": error } }),
                    None => {
                        json!({ "remote": { "path": answer.path, "entries": entries_json(&answer.entries) } })
                    }
                };
                self.push(&update);
            }
            Pending::UploadOffset(id) => match error {
                Some(error) => self.finished(id, false, error),
                None => self.start_upload(id, answer.offset),
            },
            Pending::Walk { local, resume } => {
                if let Some(error) = error {
                    warn!("listing {} for the download: {error}", answer.path);
                    self.unlisted += 1;
                    self.push(&json!({ "notice": format!("{}: {error}", answer.path) }));
                    return;
                }
                self.download_entries(answer.entries, local, resume);
            }
            // Not listed: a file (or nothing there, which its download then says).
            Pending::Probe { remote, dir, resume } if error.is_some() => {
                self.download(remote, None, dir, resume);
            }
            Pending::Probe { remote, dir, resume } => {
                let local = dir.join(local_folder_name(&remote));
                info!("download of the folder {remote} into {}", local.display());
                if let Err(e) = std::fs::create_dir_all(&local) {
                    warn!("creating {}: {e}", local.display());
                    self.push(&json!({ "notice": format!("{}: {e}", local.display()) }));
                    return;
                }
                self.download_entries(answer.entries, local, resume);
            }
            Pending::Download(id) => {
                if let Some(error) = error {
                    if let Some(link) = &self.link {
                        link.downloads.lock().expect("downloads").remove(&id);
                    }
                    self.finished(id, false, error);
                }
            }
        }
    }

    pub fn progress(&mut self, id: u32, done: u64, total: u64) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            t.done = done;
            t.total = total;
        }
        self.push_transfers();
    }

    pub fn finished(&mut self, id: u32, ok: bool, message: String) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
            t.state = if ok { "done" } else { "failed" };
            if ok {
                t.done = t.total;
            }
            t.message = message;
            let error = (!ok).then_some(t.message.as_str());
            crate::events::file(t.upload, &t.name, Some(t.total), crate::events::Via::Manager, error);
            if ok {
                info!("transfer {id} done: {}", t.message);
            } else {
                warn!("transfer {id} failed: {}", t.message);
            }
        }
        self.push_transfers();
    }

    /// No transfer running and no folder of a download still being listed
    /// (automated tests wait for this).
    pub fn idle(&self) -> bool {
        self.transfers.iter().all(|t| t.state != "running")
            && !self.pending.values().any(|p| matches!(p, Pending::Walk { .. } | Pending::Probe { .. }))
    }

    /// How many transfers failed, and folders of a download could not be listed
    /// (the command line's exit code).
    pub fn failed(&self) -> usize {
        self.transfers.iter().filter(|t| t.state == "failed").count() + self.unlisted
    }

    fn next(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn request(&mut self, op: fs_request::Op, pending: Pending) {
        let id = self.next();
        self.request_as(id, op, pending);
    }

    fn request_as(&mut self, id: u32, op: fs_request::Op, pending: Pending) {
        self.pending.insert(id, pending);
        if let Some(link) = &self.link {
            let _ = link.control.send(Msg::FsRequest(FsRequest { id, op: Some(op) }));
        }
    }

    fn push_transfers(&self) {
        self.push(&json!({ "transfers": self.transfers }));
    }

    fn push(&self, update: &Value) {
        if let Some(ui) = &self.ui {
            let _ = ui.webview.evaluate_script(&format!("window.fm && fm.update({update})"));
        }
    }
}

/// Linux: rows dragged from one pane to the other. WebKitGTK, embedded in the
/// winit window, hands the page no DOM event of a press that moves (neither the
/// press, the moves nor the release; clicks arrive), while GTK gets all of them:
/// the drag is followed here and told to the page (`fm.gtkDrag`). Files dropped
/// from the system's file manager reach the window instead (winit, `window_event`).
#[cfg(target_os = "linux")]
fn gtk_row_drag(webview: &WebView) {
    use std::cell::Cell;
    use std::rc::Rc;

    use gtk::prelude::*;
    use webkit2gtk::WebViewExt;
    use wry::WebViewExtUnix;

    let view = webview.webview();
    // Where the left button went down, and whether the pointer moved far enough.
    let press: Rc<Cell<Option<(f64, f64, bool)>>> = Rc::new(Cell::new(None));
    let tell = |view: &webkit2gtk::WebView, kind: &str, x: f64, y: f64| {
        let script = format!("window.fm && fm.gtkDrag({kind:?}, {x}, {y})");
        // run_javascript, not evaluate_javascript: the latter needs WebKitGTK 2.40 (wry uses it too).
        #[allow(deprecated)]
        view.run_javascript(&script, None::<&gtk::gio::Cancellable>, |_| {});
    };
    {
        let press = press.clone();
        view.connect_button_press_event(move |_, e| {
            if e.button() == 1 && e.event_type() == gtk::gdk::EventType::ButtonPress {
                let (x, y) = e.position();
                press.set(Some((x, y, false)));
            }
            gtk::glib::Propagation::Proceed
        });
    }
    {
        let press = press.clone();
        view.connect_motion_notify_event(move |view, e| {
            let Some((x0, y0, started)) = press.get() else { return gtk::glib::Propagation::Proceed };
            if !e.state().contains(gtk::gdk::ModifierType::BUTTON1_MASK) {
                press.set(None);
                return gtk::glib::Propagation::Proceed;
            }
            let (x, y) = e.position();
            if !started {
                if (x - x0).hypot(y - y0) < 6.0 {
                    return gtk::glib::Propagation::Proceed;
                }
                press.set(Some((x0, y0, true)));
                tell(view, "start", x0, y0);
            }
            tell(view, "move", x, y);
            gtk::glib::Propagation::Proceed
        });
    }
    view.connect_button_release_event(move |view, e| {
        if e.button() == 1
            && let Some((_, _, true)) = press.take()
        {
            let (x, y) = e.position();
            tell(view, "end", x, y);
        }
        gtk::glib::Propagation::Proceed
    });
}

/// The files under `dir`, depth first, at most `max`; `false` when some were left out.
fn walk(dir: &Path, files: &mut Vec<PathBuf>, max: usize) -> bool {
    let Ok(items) = std::fs::read_dir(dir) else { return true };
    let mut items: Vec<_> = items.flatten().collect();
    items.sort_by_key(|i| i.file_name());
    for item in items {
        // Links are not followed (one to a parent folder would never end).
        let Ok(kind) = item.file_type() else { continue };
        if kind.is_dir() {
            if !walk(&item.path(), files, max) {
                return false;
            }
        } else if kind.is_file() {
            if files.len() >= max {
                return false;
            }
            files.push(item.path());
        }
    }
    true
}

/// `base` on the remote computer followed by `parts`, with its separator (`\` when
/// `base` is a Windows path).
fn remote_join(base: &str, parts: &[String]) -> String {
    let windows = base.contains('\\') || base.as_bytes().get(1) == Some(&b':');
    let sep = if windows { '\\' } else { '/' };
    let mut out = base.to_string();
    for part in parts {
        if !out.ends_with(['\\', '/']) {
            out.push(sep);
        }
        out.push_str(part);
    }
    out
}

/// The local folder a remote folder is downloaded into: its name, or for a
/// drive ("C:") or the root a folder named after the computer side.
fn local_folder_name(remote: &str) -> String {
    let name = remote_name(remote.trim_end_matches(['\\', '/']));
    if name.is_empty() || name.ends_with(':') { "remote".to_string() } else { safe_local_name(name) }
}

/// The last part of a remote path; on Linux and macOS (a path from "/") a `\` is an
/// ordinary character of the name.
fn remote_name(remote: &str) -> &str {
    let separators: &[char] = if remote.starts_with('/') { &['/'] } else { &['\\', '/'] };
    remote.rsplit(separators).next().unwrap_or_default()
}

/// A remote name as a local one ([`nuvira_clipboard::list::clean_name`]: a Linux name
/// may hold `:` or `\`).
fn safe_local_name(name: &str) -> String {
    let clean = nuvira_clipboard::list::clean_name(name);
    if clean.is_empty() { "_".to_string() } else { clean }
}

/// `name (n).ext`.
fn numbered(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

fn full(window: &Window) -> Rect {
    let size = window.inner_size().to_logical::<f64>(crate::scale::of(window));
    crate::toolbar::wry_rect(window, 0.0, 0.0, size.width, size.height)
}

fn entries_json(entries: &[FsEntry]) -> Value {
    Value::Array(
        entries
            .iter()
            .map(|e| json!({ "name": e.name, "path": e.path, "dir": e.dir, "size": e.size, "modified": e.modified }))
            .collect(),
    )
}

/// Linux and macOS: the home folder, its Desktop, Documents and Downloads, the
/// disks of /Volumes (macOS) and /.
#[cfg(not(windows))]
fn unix_roots() -> Vec<FsEntry> {
    let folder = |name: String, path: PathBuf| FsEntry {
        name,
        path: path.to_string_lossy().into(),
        dir: true,
        ..Default::default()
    };
    let mut entries = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if let Some(name) = home.file_name() {
            entries.push(folder(name.to_string_lossy().into(), home.clone()));
        }
        for name in ["Desktop", "Documents", "Downloads"] {
            let p = home.join(name);
            if p.is_dir() {
                entries.push(folder(name.into(), p));
            }
        }
    }
    #[cfg(target_os = "macos")]
    for volume in std::fs::read_dir("/Volumes").into_iter().flatten().flatten() {
        entries.push(folder(volume.file_name().to_string_lossy().into(), volume.path()));
    }
    entries.push(folder("/".into(), PathBuf::from("/")));
    entries
}

/// This PC: "" = known folders and drives, otherwise the folder, folders first.
fn list_local(path: &str) -> Result<Value> {
    let mut entries = Vec::new();
    if path.is_empty() {
        #[cfg(not(windows))]
        return Ok(entries_json(&unix_roots()));
        #[cfg(windows)]
        {
            if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
                for name in ["Desktop", "Documents", "Downloads"] {
                    let p = home.join(name);
                    if p.is_dir() {
                        entries.push(FsEntry {
                            name: name.into(),
                            path: p.to_string_lossy().into(),
                            dir: true,
                            ..Default::default()
                        });
                    }
                }
            }
            for letter in b'A'..=b'Z' {
                let drive = format!("{}:\\", letter as char);
                if Path::new(&drive).exists() {
                    entries.push(FsEntry {
                        name: drive.trim_end_matches('\\').into(),
                        path: drive,
                        dir: true,
                        ..Default::default()
                    });
                }
            }
            return Ok(entries_json(&entries));
        }
    }
    for item in std::fs::read_dir(path).with_context(|| format!("reading {path}"))?.flatten() {
        let Ok(meta) = item.metadata() else { continue };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        entries.push(FsEntry {
            name: item.file_name().to_string_lossy().into_owned(),
            path: item.path().to_string_lossy().into_owned(),
            dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified: modified as i64,
        });
    }
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(entries_json(&entries))
}

/// With `--resume`: `local` is a file of the size given, so the interrupted
/// download had finished it. Without a known size nothing counts as complete.
fn already_complete(local: &Path, size: Option<u64>) -> bool {
    size.is_some_and(|size| std::fs::metadata(local).is_ok_and(|m| m.is_file() && m.len() == size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_file_counts_as_complete_only_with_its_size() {
        let dir = std::env::temp_dir().join(format!("nuvira-complete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (empty, full) = (dir.join("empty.txt"), dir.join("full.txt"));
        std::fs::write(&empty, b"").unwrap();
        std::fs::write(&full, b"12345").unwrap();
        // An empty file of a folder's listing (size 0 known): complete, not copied again.
        assert!(already_complete(&empty, Some(0)));
        assert!(already_complete(&full, Some(5)));
        // A different size, an unknown size (a single file asked for by path), nothing there.
        assert!(!already_complete(&full, Some(6)));
        assert!(!already_complete(&empty, None));
        assert!(!already_complete(&dir.join("missing.txt"), Some(0)));
        assert!(!already_complete(&dir, Some(0)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remote_paths_keep_the_remote_separator() {
        assert_eq!(remote_join(r"C:\Users\me", &["a".into(), "b".into()]), r"C:\Users\me\a\b");
        assert_eq!(remote_join(r"C:\", &["a".into()]), r"C:\a");
        assert_eq!(remote_join("/home/me", &["a".into(), "b".into()]), "/home/me/a/b");
        assert_eq!(remote_join("/", &["a".into()]), "/a");
        assert_eq!(remote_join("/home/me", &[]), "/home/me");
    }

    #[test]
    fn downloaded_folders_keep_their_remote_name() {
        assert_eq!(local_folder_name("/Users/m1/dir Mac à"), "dir Mac à");
        assert_eq!(local_folder_name("/Users/m1/dir/"), "dir");
        assert_eq!(local_folder_name(r"C:\Users\me\Docs\"), "Docs");
        assert_eq!(local_folder_name("/"), "remote");
        assert_eq!(local_folder_name(r"D:\"), "remote");
        assert_eq!(local_folder_name("/home/me/a:b"), "a_b");
    }

    #[test]
    fn remote_names_become_valid_local_ones() {
        assert_eq!(safe_local_name("a:b"), "a_b");
        assert_eq!(safe_local_name(".."), "_");
        assert_eq!(safe_local_name("ok name"), "ok name");
        assert_eq!(safe_local_name("evil\u{202e}txt.exe"), "eviltxt.exe");
        assert_eq!(remote_name(r"/home/me/a\b.txt"), r"a\b.txt");
        assert_eq!(remote_name(r"C:\Users\me\a.txt"), "a.txt");
    }

    /// The local files of the downloads, whatever the names on the other side.
    #[test]
    fn downloaded_files_get_clean_names_and_resume() {
        let _lock = crate::events::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("nuvira-fm-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut fm = FileManager::default();
        fm.download("/var/log/log 10:15.txt".into(), Some(100), dir.clone(), false);
        assert_eq!(fm.transfers[0].local, dir.join("log 10_15.txt"));
        // Neither an alternate stream, nor another folder, nor a hidden extension.
        for (remote, local) in [
            ("/srv/readme.txt:hidden", "readme.txt_hidden"),
            (r"/srv/..\..\Startup\x.exe", ".._.._Startup_x.exe"),
            ("/srv/evil\u{202e}txt.exe", "eviltxt.exe"),
            ("/srv/..", "_"),
            ("C:\\x\\nul.txt", "_nul.txt"),
        ] {
            fm.download(remote.into(), None, dir.clone(), false);
            assert_eq!(fm.transfers.last().unwrap().local, dir.join(local), "{remote}");
        }
        // The same name after the cleaning, at the same time: a file of its own.
        fm.download("/var/log/log 10?15.txt".into(), Some(100), dir.clone(), false);
        assert_eq!(fm.transfers.last().unwrap().local, dir.join("log 10_15 (1).txt"));

        // Interrupted: "Resume" and `--resume` find the `.part`.
        std::fs::write(dir.join("log 10_15.txt.part"), [0u8; 40]).unwrap();
        std::fs::write(dir.join("log 10_15 (1).txt.part"), [0u8; 30]).unwrap();
        let ids = [fm.transfers[0].id, fm.transfers.last().unwrap().id];
        for id in ids {
            fm.finished(id, false, "interrupted".into());
            fm.message(&json!({ "op": "resume", "id": id }).to_string());
        }
        let resumed: Vec<_> = fm.transfers.iter().rev().take(2).map(|t| (t.local.clone(), t.done)).collect();
        assert_eq!(resumed, [(dir.join("log 10_15 (1).txt"), 30), (dir.join("log 10_15.txt"), 40)]);
        let mut again = FileManager::default();
        again.download("/var/log/log 10:15.txt".into(), Some(100), dir.clone(), true);
        assert_eq!(again.transfers[0].done, 40);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_is_walked_with_a_limit() {
        let dir = std::env::temp_dir().join(format!("nuvira-walk-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub").join("deeper")).unwrap();
        for f in ["a.txt", "sub/b.txt", "sub/deeper/c.txt"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let mut files = Vec::new();
        assert!(walk(&dir, &mut files, 10));
        assert_eq!(files.len(), 3);
        let mut few = Vec::new();
        assert!(!walk(&dir, &mut few, 2));
        assert_eq!(few.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
