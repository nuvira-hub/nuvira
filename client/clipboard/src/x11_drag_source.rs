//! Linux X11: the viewer drags the remote files on this desktop (A15 b).
//!
//! The pointer left the viewer's window with the left button held over remote
//! files (the agent named them, `DragOut`): from there this is an XDND source
//! (<https://freedesktop.org/wiki/Specifications/XDND/>, version 5) offering
//! `text/uri-list`, which every file manager takes in a drop (Nemo, Nautilus,
//! Caja, Dolphin, Thunar, PCManFM; Nemo asks for the list while the pointer
//! moves over it and again at the drop). The URIs name the files in a FUSE file
//! system of ours (`fuse_files`, mounted for drags at
//! `$XDG_RUNTIME_DIR/nuvira/drag/<pid>`): their contents come from the agent
//! only while the file manager copies them, as for a paste, so a drag that is
//! cancelled (Esc, or released where nothing takes files) fetched nothing and
//! leaves nothing behind. Without FUSE the files are fetched into
//! `~/.cache/nuvira/drag/<pid>` once released over a window that takes them,
//! before the drop is sent (removed when the viewer ends).
//!
//! XDS (`XdndDirectSave0`) is not used: it names one file per drag, Nemo takes
//! it only through a branch that cannot run (`nemo-icon-dnd.c`), Nautilus 4
//! dropped it; all of them take `text/uri-list`.
//!
//! The window that had the press keeps the pointer (X's implicit grab), so the
//! drag cannot grab it: it follows the pointer by asking where it is
//! (`QueryPointer`, every 10 ms). The keyboard it grabs, as drags do, for Esc
//! (without the grab, from the keyboard's state, `QueryKeymap`, which can miss a
//! quick press). The release still goes to the viewer's window, which sends
//! it to the agent as any other. On a Wayland desktop the viewer is an X11
//! window through XWayland: there the drop reaches X11 windows only.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, GrabStatus,
    KeyButMask, PropMode, SelectionNotifyEvent, SelectionRequestEvent, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::share::RemoteFiles;

/// The XDND version spoken (and the lowest taken: older targets are skipped).
const XDND_VERSION: u8 = 5;
const MIN_VERSION: u8 = 3;
const XK_ESCAPE: u32 = 0xff1b;
/// How often the pointer is looked at.
const TICK: Duration = Duration::from_millis(10);
/// How long a target may take to answer a position (then it counts as refusing).
const STATUS_WAIT: Duration = Duration::from_secs(2);
/// How long after a drag Esc is still taken for it (see [`Source::dragging`]).
const ESC_AFTER: Duration = Duration::from_millis(500);
/// How long a target may take to finish a drop (it reads the list first).
const FINISH_WAIT: Duration = Duration::from_secs(30);

/// How a drag of the remote files here ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// Dropped where files are taken (they are being copied there).
    Copied,
    /// Cancelled (Esc), or dropped where nothing is taken.
    Nothing,
}

/// The viewer's drags of remote files: the file system they are shown in
/// (mounted at the first drag, unmounted when this is dropped) and the drag
/// running, if any.
pub struct Source {
    fuse: std::sync::OnceLock<Option<Arc<crate::fuse_files::Mounted>>>,
    copies: AtomicU32,
    dragging: Arc<AtomicBool>,
    /// When the last drag ended.
    ended: Arc<std::sync::Mutex<Option<Instant>>>,
    /// Without FUSE: where the files are fetched (created at the first drop).
    fetched: PathBuf,
}

impl Default for Source {
    fn default() -> Self {
        Self::new()
    }
}

impl Source {
    pub fn new() -> Self {
        Self {
            fuse: Default::default(),
            copies: Default::default(),
            dragging: Default::default(),
            ended: Default::default(),
            fetched: PathBuf::new(),
        }
    }

    /// A drag of the remote files is running, or ended a moment ago: Esc is
    /// the drag's, not the remote computer's (the drag sees the key in the
    /// keyboard's state, maybe before the window gets its press).
    pub fn dragging(&self) -> bool {
        self.dragging.load(Ordering::Acquire)
            || self.ended.lock().expect("ended").is_some_and(|t| t.elapsed() < ESC_AFTER)
    }

    /// Drags `files` (the other side's) from where the pointer is, until the
    /// left button is released or Esc is pressed; `own` is the viewer's window
    /// (not a target). The drag runs on a thread of its own: this returns at
    /// once, `done` is called with how it ended.
    pub fn start(
        &mut self,
        files: RemoteFiles,
        own: Option<u32>,
        done: impl FnOnce(Result<Dropped>) + Send + 'static,
    ) -> Result<()> {
        if self.dragging.swap(true, Ordering::AcqRel) {
            bail!("a drag of remote files is already running");
        }
        let copy = self.copies.fetch_add(1, Ordering::Relaxed) + 1;
        if self.fetched.as_os_str().is_empty() {
            // Also removes what viewers no longer running fetched there.
            self.fetched = crate::x11_files::cache_root("drag");
        }
        let fuse = self
            .fuse
            .get_or_init(|| {
                crate::fuse_files::Mounted::mount(&crate::fuse_files::mount_point_for("drag"))
                    .inspect_err(|e| info!("dragged files fetched before the drop: {e:#}"))
                    .ok()
                    .map(Arc::new)
            })
            .clone();
        let items = match &fuse {
            Some(fuse) => Items::Mounted(fuse.add(copy, files)),
            None => {
                let dir = self.fetched.join(copy.to_string());
                Items::Fetch { paths: crate::x11_files::top_level(&files, &dir), files, dir }
            }
        };
        let (dragging, ended) = (self.dragging.clone(), self.ended.clone());
        let spawned = std::thread::Builder::new().name("drag-out".into()).spawn(move || {
            // The mount stays while the drag's thread may still name it.
            let _fuse = fuse;
            let result = run(items, own);
            *ended.lock().expect("ended") = Some(Instant::now());
            dragging.store(false, Ordering::Release);
            done(result);
        });
        if let Err(e) = spawned {
            self.dragging.store(false, Ordering::Release);
            return Err(e.into());
        }
        Ok(())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        // Copies still running from the mount end with it (as for pastes).
        drop(self.fuse.take());
        if !self.fetched.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.fetched);
        }
    }
}

/// What the drag names: the top-level items.
enum Items {
    /// In the FUSE file system: there at once.
    Mounted(Vec<PathBuf>),
    /// Fetched into `dir` before the drop.
    Fetch { files: RemoteFiles, dir: PathBuf, paths: Vec<PathBuf> },
}

impl Items {
    fn paths(&self) -> &[PathBuf] {
        match self {
            Items::Mounted(paths) | Items::Fetch { paths, .. } => paths,
        }
    }
}

/// A window that takes drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    /// The window under the pointer that is `XdndAware` (the messages name it).
    window: u32,
    /// Where the messages are sent: its `XdndProxy`, or itself.
    send_to: u32,
    version: u8,
}

/// A message for a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Out {
    Enter(Target),
    Position(Target, i16, i16),
    Leave(Target),
    Drop(Target),
}

/// What to do at the release of the button.
#[derive(Debug, PartialEq, Eq)]
enum Release {
    /// The target's answer to the last position is still awaited.
    Wait,
    /// Dropped on the target, which takes it.
    Drop(Target),
    /// Not dropped: left (the target, if any, is told).
    Leave(Option<Target>),
}

/// The source's side of XDND, without X: what to send as the pointer moves
/// over targets and they answer.
#[derive(Default)]
struct Xdnd {
    target: Option<Target>,
    /// A position was sent and its status not received yet (since when).
    waiting: Option<Instant>,
    /// The pointer moved while waiting: a position is due at the status.
    moved: bool,
    accepted: bool,
    at: (i16, i16),
}

impl Xdnd {
    /// The pointer is at `(x, y)` over `under` (`None`: no window taking drags).
    fn pointer(&mut self, under: Option<Target>, x: i16, y: i16, now: Instant, out: &mut Vec<Out>) {
        let moved = (x, y) != self.at;
        self.at = (x, y);
        if under != self.target {
            if let Some(old) = self.target.take() {
                out.push(Out::Leave(old));
            }
            self.waiting = None;
            self.moved = false;
            self.accepted = false;
            if let Some(new) = under {
                out.push(Out::Enter(new));
                out.push(Out::Position(new, x, y));
                self.waiting = Some(now);
                self.target = Some(new);
            }
            return;
        }
        let Some(target) = self.target else { return };
        if !moved {
            return;
        }
        // One position at a time: the next once the target answered (or gave up).
        if self.waiting.is_some_and(|since| now.duration_since(since) < STATUS_WAIT) {
            self.moved = true;
        } else {
            out.push(Out::Position(target, x, y));
            self.waiting = Some(now);
            self.moved = false;
        }
    }

    /// `XdndStatus` from `window`.
    fn status(&mut self, window: u32, accept: bool, now: Instant, out: &mut Vec<Out>) {
        let Some(target) = self.target.filter(|t| t.window == window) else { return };
        self.waiting = None;
        self.accepted = accept;
        if std::mem::take(&mut self.moved) {
            out.push(Out::Position(target, self.at.0, self.at.1));
            self.waiting = Some(now);
        }
    }

    /// The button was released.
    fn release(&mut self, now: Instant) -> Release {
        let Some(target) = self.target else { return Release::Leave(None) };
        if self.waiting.is_some_and(|since| now.duration_since(since) < STATUS_WAIT) {
            return Release::Wait;
        }
        self.target = None;
        if self.accepted && self.waiting.is_none() {
            Release::Drop(target)
        } else {
            Release::Leave(Some(target))
        }
    }

    /// Esc: the target, if any, is left.
    fn cancel(&mut self) -> Option<Out> {
        self.target.take().map(Out::Leave)
    }
}

struct Atoms {
    aware: u32,
    proxy: u32,
    enter: u32,
    position: u32,
    status: u32,
    leave: u32,
    drop: u32,
    finished: u32,
    selection: u32,
    type_list: u32,
    copy: u32,
    targets: u32,
    uri_list: u32,
    time: u32,
}

fn atoms(conn: &RustConnection) -> Result<Atoms> {
    let intern = |name: &[u8]| -> Result<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
    Ok(Atoms {
        aware: intern(b"XdndAware")?,
        proxy: intern(b"XdndProxy")?,
        enter: intern(b"XdndEnter")?,
        position: intern(b"XdndPosition")?,
        status: intern(b"XdndStatus")?,
        leave: intern(b"XdndLeave")?,
        drop: intern(b"XdndDrop")?,
        finished: intern(b"XdndFinished")?,
        selection: intern(b"XdndSelection")?,
        type_list: intern(b"XdndTypeList")?,
        copy: intern(b"XdndActionCopy")?,
        targets: intern(b"TARGETS")?,
        uri_list: intern(b"text/uri-list")?,
        time: intern(b"NUVIRA_DRAG_TIME")?,
    })
}

/// The X side of one drag.
struct Drag<'a> {
    conn: &'a RustConnection,
    atoms: Atoms,
    root: u32,
    window: u32,
    own: Option<u32>,
    /// The server's time when the drag took the selection, and when that was here.
    time0: (u32, Instant),
    uris: Vec<u8>,
}

fn run(items: Items, own: Option<u32>) -> Result<Dropped> {
    let (conn, screen) = x11rb::connect(None).context("X11 display for the drag")?;
    let root = conn.setup().roots[screen].root;
    let atoms = atoms(&conn)?;
    let pointer = conn.query_pointer(root)?.reply()?;
    if !button1(pointer.mask) {
        bail!("the button was released before the drag could start");
    }
    let window = conn.generate_id()?;
    conn.create_window(
        0,
        window,
        root,
        -10,
        -10,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    let types = [atoms.uri_list];
    conn.change_property32(PropMode::REPLACE, window, atoms.type_list, AtomEnum::ATOM, &types)?;
    let time = server_time(&conn, window, atoms.time)?;
    conn.set_selection_owner(window, atoms.selection, time)?;
    if conn.get_selection_owner(atoms.selection)?.reply()?.owner != window {
        bail!("the drag's selection is taken by another program");
    }
    let uris: String =
        items.paths().iter().map(|p| format!("{}\r\n", crate::x11_files::file_uri(p))).collect();
    let escape = crate::x11_drag::keycode(&conn, XK_ESCAPE)?;
    // The keyboard for the drag: Esc comes as an event, and does not reach the
    // viewer's window (nor the remote computer).
    let grabbed = conn
        .grab_keyboard(false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?
        .reply()
        .is_ok_and(|r| r.status == GrabStatus::SUCCESS);
    if !grabbed {
        debug!("keyboard not grabbed for the drag: Esc read from its state");
    }
    let mut drag = Drag {
        conn: &conn,
        atoms,
        root,
        window,
        own,
        time0: (time, Instant::now()),
        uris: uris.into_bytes(),
    };
    info!(entries = items.paths().len(), "remote files dragged here");
    let result = drag.follow(&items, escape, grabbed);
    if grabbed {
        let _ = conn.ungrab_keyboard(x11rb::CURRENT_TIME);
    }
    let _ = conn.destroy_window(window);
    let _ = conn.flush();
    if let Ok(dropped) = &result {
        info!(?dropped, "drag of the remote files over");
    }
    result
}

/// The server's current time: a change of a property of `window` (its event
/// carries the time). Needed for the selection, whose requests carry times.
fn server_time(conn: &RustConnection, window: u32, property: u32) -> Result<u32> {
    conn.change_property8(PropMode::APPEND, window, property, AtomEnum::STRING, b"")?;
    conn.flush()?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        match conn.poll_for_event()? {
            Some(Event::PropertyNotify(e)) if e.window == window && e.atom == property => return Ok(e.time),
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    bail!("the X server did not tell its time")
}

impl Drag<'_> {
    /// The drag, from the pointer's moves to the drop or the cancel.
    fn follow(&mut self, items: &Items, escape: Option<u8>, grabbed: bool) -> Result<Dropped> {
        let mut xdnd = Xdnd::default();
        let mut out = Vec::new();
        let mut released_at = None;
        loop {
            let now = Instant::now();
            let mut esc = false;
            while let Some(event) = self.conn.poll_for_event()? {
                match event {
                    Event::SelectionRequest(req) => self.answer(&req)?,
                    Event::ClientMessage(m) if m.window == self.window && m.type_ == self.atoms.status => {
                        let data = m.data.as_data32();
                        xdnd.status(data[0], data[1] & 1 == 1 && data[4] != x11rb::NONE, now, &mut out);
                    }
                    Event::KeyPress(k) if Some(k.detail) == escape => esc = true,
                    _ => {}
                }
            }
            self.send(&out)?;
            out.clear();
            if !grabbed && let Some(code) = escape {
                esc |= pressed(&self.conn.query_keymap()?.reply()?.keys, code);
            }
            if esc {
                debug!("drag of the remote files cancelled (Esc)");
                if let Some(leave) = xdnd.cancel() {
                    self.send(&[leave])?;
                }
                return Ok(Dropped::Nothing);
            }
            let pointer = self.conn.query_pointer(self.root)?.reply()?;
            let held = button1(pointer.mask);
            if held && released_at.is_none() {
                let under = self.target_at(pointer.root_x, pointer.root_y)?;
                xdnd.pointer(under, pointer.root_x, pointer.root_y, now, &mut out);
                self.send(&out)?;
                out.clear();
            } else {
                released_at.get_or_insert(now);
                match xdnd.release(now) {
                    Release::Wait => {}
                    Release::Leave(target) => {
                        if let Some(target) = target {
                            self.send(&[Out::Leave(target)])?;
                        }
                        debug!(over = target.is_some(), "released where files are not taken");
                        return Ok(Dropped::Nothing);
                    }
                    Release::Drop(target) => return self.drop_on(target, items),
                }
            }
            std::thread::sleep(TICK);
        }
    }

    /// Drops on `target` (fetching the files first without FUSE) and waits for
    /// it to finish, answering its requests for the list meanwhile.
    fn drop_on(&mut self, target: Target, items: &Items) -> Result<Dropped> {
        if let Items::Fetch { files, dir, .. } = items {
            let start = Instant::now();
            let (files, dir) = (files.clone(), dir.clone());
            let fetch = std::thread::spawn(move || crate::x11_files::fetch_all(&files, &dir));
            while !fetch.is_finished() {
                self.serve()?;
                std::thread::sleep(TICK);
            }
            match fetch.join() {
                Ok(Ok(_)) => info!(ms = start.elapsed().as_millis() as u64, "dragged files fetched"),
                Ok(Err(e)) => {
                    warn!("dragged files not fetched: {e:#}");
                    self.send(&[Out::Leave(target)])?;
                    return Ok(Dropped::Nothing);
                }
                Err(_) => bail!("fetching the dragged files panicked"),
            }
        }
        self.send(&[Out::Drop(target)])?;
        let start = Instant::now();
        while start.elapsed() < FINISH_WAIT {
            while let Some(event) = self.conn.poll_for_event()? {
                match event {
                    Event::SelectionRequest(req) => self.answer(&req)?,
                    Event::ClientMessage(m) if m.window == self.window && m.type_ == self.atoms.finished => {
                        let data = m.data.as_data32();
                        // Before version 5 the target does not say whether it took it.
                        let taken = target.version < 5 || data[1] & 1 == 1;
                        debug!(taken, action = data[2], "the target finished the drop");
                        return Ok(if taken { Dropped::Copied } else { Dropped::Nothing });
                    }
                    _ => {}
                }
            }
            std::thread::sleep(TICK);
        }
        warn!("the target did not finish the drop in {} s", FINISH_WAIT.as_secs());
        Ok(Dropped::Copied)
    }

    /// Answers the requests that came, without anything else.
    fn serve(&self) -> Result<()> {
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::SelectionRequest(req) = event {
                self.answer(&req)?;
            }
        }
        Ok(())
    }

    /// A time for the target's requests: the server's, moved on as here.
    fn now(&self) -> u32 {
        self.time0.0.wrapping_add(self.time0.1.elapsed().as_millis() as u32).max(1)
    }

    fn send(&self, out: &[Out]) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        let a = &self.atoms;
        let w = self.window;
        for message in out {
            let (target, kind, data) = match *message {
                Out::Enter(t) => {
                    (t, a.enter, [w, u32::from(t.version.min(XDND_VERSION)) << 24, a.uri_list, 0, 0])
                }
                Out::Position(t, x, y) => {
                    (t, a.position, [w, 0, (x as u16 as u32) << 16 | y as u16 as u32, self.now(), a.copy])
                }
                Out::Leave(t) => (t, a.leave, [w, 0, 0, 0, 0]),
                Out::Drop(t) => (t, a.drop, [w, 0, self.now(), 0, 0]),
            };
            debug!(?message, "xdnd");
            let event = ClientMessageEvent::new(32, target.window, kind, data);
            self.conn.send_event(false, target.send_to, EventMask::NO_EVENT, event)?;
        }
        self.conn.flush()?;
        Ok(())
    }

    /// The window taking drags under `(x, y)`, if any: the first `XdndAware`
    /// one going down from the root (a top-level, inside its frame). The
    /// viewer's own window is none.
    fn target_at(&self, x: i16, y: i16) -> Result<Option<Target>> {
        let mut window = self.root;
        for _ in 0..32 {
            let child = self.conn.translate_coordinates(self.root, window, x, y)?.reply()?.child;
            if child == x11rb::NONE {
                return Ok(None);
            }
            window = child;
            if Some(window) == self.own {
                return Ok(None);
            }
            // A proxy that names itself (XDND: else a leftover of a crash).
            let proxy = self
                .window_property(window, self.atoms.proxy)?
                .filter(|&p| self.window_property(p, self.atoms.proxy).ok().flatten() == Some(p));
            let aware = self.aware(proxy.unwrap_or(window))?;
            if let Some(version) = aware {
                if version < MIN_VERSION {
                    return Ok(None);
                }
                return Ok(Some(Target { window, send_to: proxy.unwrap_or(window), version }));
            }
        }
        Ok(None)
    }

    fn aware(&self, window: u32) -> Result<Option<u8>> {
        let reply = self.conn.get_property(false, window, self.atoms.aware, AtomEnum::ATOM, 0, 1)?.reply();
        Ok(reply.ok().and_then(|r| r.value32().and_then(|mut v| v.next())).map(|v| v.min(255) as u8))
    }

    fn window_property(&self, window: u32, property: u32) -> Result<Option<u32>> {
        let reply = self.conn.get_property(false, window, property, AtomEnum::WINDOW, 0, 1)?.reply();
        Ok(reply.ok().and_then(|r| r.value32().and_then(|mut v| v.next())).filter(|&w| w != x11rb::NONE))
    }

    /// Answers a request for the dragged list (`text/uri-list`).
    fn answer(&self, req: &SelectionRequestEvent) -> Result<()> {
        let a = &self.atoms;
        let property = if req.property == x11rb::NONE { req.target } else { req.property };
        let answered = if req.selection != a.selection || req.owner != self.window {
            false
        } else if req.target == a.targets {
            let list = [a.targets, a.uri_list];
            self.conn.change_property32(PropMode::REPLACE, req.requestor, property, AtomEnum::ATOM, &list)?;
            true
        } else if req.target == a.uri_list {
            debug!(requestor = req.requestor, "the target reads the dragged list");
            self.conn.change_property8(PropMode::REPLACE, req.requestor, property, a.uri_list, &self.uris)?;
            true
        } else {
            false
        };
        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if answered { property } else { x11rb::NONE },
        };
        self.conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify)?;
        self.conn.flush()?;
        Ok(())
    }
}

/// Whether the left button is down in a pointer's state.
fn button1(mask: KeyButMask) -> bool {
    u16::from(mask) & u16::from(KeyButMask::BUTTON1) != 0
}

/// Whether key `code` is down in a `QueryKeymap` answer.
fn pressed(keys: &[u8; 32], code: u8) -> bool {
    keys[code as usize / 8] & (1 << (code % 8)) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Target = Target { window: 10, send_to: 10, version: 5 };
    const B: Target = Target { window: 20, send_to: 21, version: 4 };

    #[test]
    fn enters_positions_and_leaves_targets() {
        let t0 = Instant::now();
        let mut x = Xdnd::default();
        let mut out = Vec::new();
        // Over nothing: nothing sent.
        x.pointer(None, 1, 1, t0, &mut out);
        assert!(out.is_empty());
        // Over A: enter and a first position.
        x.pointer(Some(A), 5, 6, t0, &mut out);
        assert_eq!(out, vec![Out::Enter(A), Out::Position(A, 5, 6)]);
        out.clear();
        // Moves while the status is awaited: held back, sent with the status.
        x.pointer(Some(A), 7, 8, t0, &mut out);
        x.pointer(Some(A), 9, 9, t0, &mut out);
        assert!(out.is_empty());
        x.status(A.window, true, t0, &mut out);
        assert_eq!(out, vec![Out::Position(A, 9, 9)]);
        out.clear();
        // A status of another window counts for nothing.
        x.status(B.window, false, t0, &mut out);
        assert!(out.is_empty());
        x.status(A.window, true, t0, &mut out);
        // Same place: nothing to send.
        x.pointer(Some(A), 9, 9, t0, &mut out);
        assert!(out.is_empty());
        // Over B: A left, B entered.
        x.pointer(Some(B), 30, 40, t0, &mut out);
        assert_eq!(out, vec![Out::Leave(A), Out::Enter(B), Out::Position(B, 30, 40)]);
        out.clear();
        // Out of every target: B left.
        x.pointer(None, 0, 0, t0, &mut out);
        assert_eq!(out, vec![Out::Leave(B)]);
    }

    #[test]
    fn released_on_a_target_that_takes_it_drops() {
        let t0 = Instant::now();
        let mut x = Xdnd::default();
        let mut out = Vec::new();
        x.pointer(Some(A), 5, 6, t0, &mut out);
        // The answer to the position is awaited first.
        assert_eq!(x.release(t0), Release::Wait);
        x.status(A.window, true, t0, &mut out);
        assert_eq!(x.release(t0), Release::Drop(A));
    }

    #[test]
    fn released_where_files_are_not_taken_leaves() {
        let t0 = Instant::now();
        let mut x = Xdnd::default();
        let mut out = Vec::new();
        assert_eq!(x.release(t0), Release::Leave(None));
        x.pointer(Some(A), 5, 6, t0, &mut out);
        x.status(A.window, false, t0, &mut out);
        assert_eq!(x.release(t0), Release::Leave(Some(A)));
        // A target that never answers: left once it had its time.
        let mut x = Xdnd::default();
        x.pointer(Some(B), 5, 6, t0, &mut out);
        assert_eq!(x.release(t0), Release::Wait);
        assert_eq!(x.release(t0 + STATUS_WAIT), Release::Leave(Some(B)));
    }

    #[test]
    fn a_silent_target_gets_positions_again_after_a_while() {
        let t0 = Instant::now();
        let mut x = Xdnd::default();
        let mut out = Vec::new();
        x.pointer(Some(A), 1, 1, t0, &mut out);
        out.clear();
        x.pointer(Some(A), 2, 2, t0 + STATUS_WAIT, &mut out);
        assert_eq!(out, vec![Out::Position(A, 2, 2)]);
    }

    #[test]
    fn esc_leaves_the_target() {
        let t0 = Instant::now();
        let mut x = Xdnd::default();
        let mut out = Vec::new();
        assert_eq!(x.cancel(), None);
        x.pointer(Some(A), 1, 1, t0, &mut out);
        assert_eq!(x.cancel(), Some(Out::Leave(A)));
        assert_eq!(x.cancel(), None);
    }

    #[test]
    fn keymap_bits() {
        let mut keys = [0u8; 32];
        keys[1] = 0b0000_0010; // keycode 9: Esc on PC keyboards
        assert!(pressed(&keys, 9));
        assert!(!pressed(&keys, 8));
        assert!(!pressed(&keys, 10));
    }
}
