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
//! it to the agent as any other.
//!
//! On a Wayland desktop the viewer is an X11 window through XWayland, and the
//! compositor carries an X11 drag on to its own (Wayland) windows only if the
//! drag began over an X11 window: it looks where the pointer is when
//! `XdndSelection` gets an owner (Mutter, `meta-xwayland-dnd.c`
//! `find_dnd_candidate_device`: the pointer's surface must be XWayland's; KWin,
//! `Dnd::selectionClaimed`: the focused pointer surface, which stays the
//! viewer's while the button is held). The agent's answer comes when the
//! pointer is already out of the window, too late for Mutter: so the viewer
//! takes the selection ahead ([`Source::arm`]), while the button is held near
//! the window's edge. Until files come no `XdndEnter` is sent, so no window
//! sees a drag (Mutter and KWin set no drag target, and let the X11 source
//! draw the pointer); `TARGETS` already names `text/uri-list`, as Mutter reads
//! it once, when the selection gets its owner. Without files it is let go at the
//! release, or as soon as the pointer is back well inside the window.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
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
/// How often a target that refused is asked again while the pointer is still:
/// KWin answers a position at once, before the Wayland window under it has
/// said what it takes, and asks nothing more itself.
const ASK_AGAIN: Duration = Duration::from_millis(100);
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
/// (mounted at the first drag, unmounted when this is dropped), the drag
/// running, if any, and the selection taken ahead of one.
pub struct Source {
    fuse: std::sync::OnceLock<Option<Arc<crate::fuse_files::Mounted>>>,
    copies: AtomicU32,
    dragging: Arc<AtomicBool>,
    /// When the last drag ended.
    ended: Arc<Mutex<Option<Instant>>>,
    /// Without FUSE: where the files are fetched (created at the first drop).
    fetched: PathBuf,
    /// The selection taken ahead ([`Source::arm`]), shared with its thread.
    armed: Option<Arc<Mutex<Slot>>>,
}

/// Called once with how a drag ended.
type Done = Box<dyn FnOnce(Result<Dropped>) + Send>;

/// Between [`Source`] and the thread that took the selection ahead.
enum Slot {
    /// The selection is the thread's; nothing is dragged yet.
    Armed,
    /// Files came: the thread drags them.
    Go(Items, Option<u32>, Done),
    /// Not wanted any more: the thread lets the selection go.
    Disarm,
    /// The thread is done with the slot (or about to be): a drag starts afresh.
    Closed,
}

/// What the armed thread does after a look at the slot.
enum Next {
    Wait,
    Drag(Items, Option<u32>, Done),
    Stop,
}

impl Slot {
    /// The thread's look, the left button held or not: files are dragged;
    /// without them it waits while armed and held, else it stops. Except for
    /// waiting, the slot is closed: what [`Source`] puts there afterwards is
    /// not taken.
    fn next(&mut self, held: bool) -> Next {
        match std::mem::replace(self, Slot::Closed) {
            Slot::Armed if held => {
                *self = Slot::Armed;
                Next::Wait
            }
            Slot::Go(items, own, done) => Next::Drag(items, own, done),
            Slot::Armed | Slot::Disarm | Slot::Closed => Next::Stop,
        }
    }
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
            armed: None,
        }
    }

    /// A drag of the remote files is running, or ended a moment ago: Esc is
    /// the drag's, not the remote computer's (the drag sees the key in the
    /// keyboard's state, maybe before the window gets its press).
    pub fn dragging(&self) -> bool {
        self.dragging.load(Ordering::Acquire)
            || self.ended.lock().expect("ended").is_some_and(|t| t.elapsed() < ESC_AFTER)
    }

    /// Takes `XdndSelection` now, while the pointer is still over the viewer's
    /// window with the left button held (near its edge, maybe on the way out):
    /// on a Wayland desktop the compositor carries a drag on to its own
    /// windows only if it began over an X11 window (see the module). Nothing
    /// is offered until [`Source::start`]; without it the selection is let go
    /// at [`Source::disarm`] or when the button is released. On a thread of
    /// its own: this returns at once.
    pub fn arm(&mut self) {
        if self.dragging.load(Ordering::Acquire) {
            return;
        }
        if self.armed.as_ref().is_some_and(|slot| matches!(*slot.lock().expect("slot"), Slot::Armed)) {
            return;
        }
        let slot = Arc::new(Mutex::new(Slot::Armed));
        let shared = slot.clone();
        let spawned = std::thread::Builder::new().name("drag-armed".into()).spawn(move || armed(&shared));
        match spawned {
            Ok(_) => self.armed = Some(slot),
            Err(e) => debug!("selection not taken ahead: {e}"),
        }
    }

    /// The selection taken ahead is not needed (no files, or the pointer is
    /// back inside the window): let go. A drag already given to it goes on.
    pub fn disarm(&mut self) {
        if let Some(slot) = self.armed.take() {
            let mut slot = slot.lock().expect("slot");
            if matches!(*slot, Slot::Armed) {
                *slot = Slot::Disarm;
            }
        }
    }

    /// Drags `files` (the other side's) from where the pointer is, until the
    /// left button is released or Esc is pressed; `own` is the viewer's window
    /// (not a target). With the selection taken ahead, its thread drags them.
    /// The drag runs on a thread of its own: this returns at once, `done` is
    /// called with how it ended.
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
        let done: Done = Box::new(move |result| {
            // The mount stays while the drag's thread may still name it.
            drop(fuse);
            *ended.lock().expect("ended") = Some(Instant::now());
            dragging.store(false, Ordering::Release);
            done(result);
        });
        if let Some(slot) = self.armed.take() {
            let mut slot = slot.lock().expect("slot");
            if matches!(*slot, Slot::Armed) {
                debug!("the remote files dragged with the selection taken ahead");
                *slot = Slot::Go(items, own, done);
                return Ok(());
            }
        }
        // `done` clears `dragging` only once called: an error here clears it.
        let dragging = self.dragging.clone();
        let spawned = std::thread::Builder::new().name("drag-out".into()).spawn(move || {
            let result = Prepared::new().and_then(|mut p| p.drag(&items, own));
            done(result);
        });
        if let Err(e) = spawned {
            dragging.store(false, Ordering::Release);
            return Err(e.into());
        }
        Ok(())
    }
}

/// The thread of a selection taken ahead: holds it until files come (then
/// drags them) or it is not wanted (disarmed, or the button released).
fn armed(slot: &Mutex<Slot>) {
    let prepared = Prepared::new().inspect_err(|e| debug!("selection not taken ahead: {e:#}")).ok();
    if prepared.is_some() {
        debug!("drag selection taken ahead");
    }
    loop {
        // The button, seen before the slot: files put there while it was held
        // are still dragged (the drag then sees the release itself).
        let held = prepared.as_ref().is_some_and(|p| p.serve().is_ok() && p.held().unwrap_or(false));
        match slot.lock().expect("slot").next(held) {
            Next::Wait => std::thread::sleep(TICK),
            Next::Stop => {
                debug!(held, "drag selection taken ahead let go");
                return;
            }
            Next::Drag(items, own, done) => {
                let result = match prepared {
                    Some(mut p) => p.drag(&items, own),
                    None => Prepared::new().and_then(|mut p| p.drag(&items, own)),
                };
                done(result);
                return;
            }
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.disarm();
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
    /// The target refused so far: asked once more, at the release, before
    /// it is left (the position to send; the answer is awaited as for `Wait`).
    Ask(Out),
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
    /// When the last position was sent.
    sent: Option<Instant>,
    /// Asked once more at the release.
    asked: bool,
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
                self.sent = Some(now);
                self.target = Some(new);
            }
            return;
        }
        let Some(target) = self.target else { return };
        // One position at a time: the next once the target answered (or gave up).
        let waiting = self.waiting.is_some_and(|since| now.duration_since(since) < STATUS_WAIT);
        if !moved {
            // Still: a refusing target is asked again now and then, as it may
            // take the files once its own window has had its say (KWin).
            let due = self.sent.is_none_or(|sent| now.duration_since(sent) >= ASK_AGAIN);
            if !self.accepted && !waiting && due {
                out.push(Out::Position(target, x, y));
                self.waiting = Some(now);
                self.sent = Some(now);
            }
            return;
        }
        if waiting {
            self.moved = true;
        } else {
            out.push(Out::Position(target, x, y));
            self.waiting = Some(now);
            self.sent = Some(now);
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
            self.sent = Some(now);
        }
    }

    /// The button was released.
    fn release(&mut self, now: Instant) -> Release {
        let Some(target) = self.target else { return Release::Leave(None) };
        if self.waiting.is_some_and(|since| now.duration_since(since) < STATUS_WAIT) {
            return Release::Wait;
        }
        // KWin hands the drop to the Wayland window at the release, and that
        // window may say only then that it takes the files.
        if !self.accepted && self.waiting.is_none() && !std::mem::replace(&mut self.asked, true) {
            self.waiting = Some(now);
            self.sent = Some(now);
            return Release::Ask(Out::Position(target, self.at.0, self.at.1));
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
    // All asked at once: one round trip (the selection is taken right after).
    let names: [&[u8]; 14] = [
        b"XdndAware",
        b"XdndProxy",
        b"XdndEnter",
        b"XdndPosition",
        b"XdndStatus",
        b"XdndLeave",
        b"XdndDrop",
        b"XdndFinished",
        b"XdndSelection",
        b"XdndTypeList",
        b"XdndActionCopy",
        b"TARGETS",
        b"text/uri-list",
        b"NUVIRA_DRAG_TIME",
    ];
    let cookies = names.map(|name| conn.intern_atom(false, name));
    let mut atoms = [0u32; 14];
    for (atom, cookie) in atoms.iter_mut().zip(cookies) {
        *atom = cookie?.reply()?.atom;
    }
    let [
        aware,
        proxy,
        enter,
        position,
        status,
        leave,
        drop,
        finished,
        selection,
        type_list,
        copy,
        targets,
        uri_list,
        time,
    ] = atoms;
    Ok(Atoms {
        aware,
        proxy,
        enter,
        position,
        status,
        leave,
        drop,
        finished,
        selection,
        type_list,
        copy,
        targets,
        uri_list,
        time,
    })
}

/// The X side of a drag: a window of its own that owns `XdndSelection` (taken
/// as soon as this is made, maybe ahead of the drag; let go when dropped).
struct Prepared {
    conn: RustConnection,
    atoms: Atoms,
    root: u32,
    window: u32,
    own: Option<u32>,
    /// The server's time when the selection was taken, and when that was here.
    time0: (u32, Instant),
    /// The dragged list (`text/uri-list`): empty until there are files.
    uris: Vec<u8>,
}

impl Prepared {
    /// Connects, makes the window and takes the selection, first of all (the
    /// compositor looks where the pointer is when it is taken).
    fn new() -> Result<Self> {
        let (conn, screen) = x11rb::connect(None).context("X11 display for the drag")?;
        let root = conn.setup().roots[screen].root;
        let atoms = atoms(&conn)?;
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
        // At once: the server's time is asked afterwards (a round trip).
        conn.set_selection_owner(window, atoms.selection, x11rb::CURRENT_TIME)?;
        conn.flush()?;
        let types = [atoms.uri_list];
        conn.change_property32(PropMode::REPLACE, window, atoms.type_list, AtomEnum::ATOM, &types)?;
        let mut prepared =
            Prepared { conn, atoms, root, window, own: None, time0: (0, Instant::now()), uris: Vec::new() };
        let time = server_time(&prepared.conn, window, prepared.atoms.time)?;
        prepared.time0 = (time, Instant::now());
        if prepared.conn.get_selection_owner(prepared.atoms.selection)?.reply()?.owner != window {
            bail!("the drag's selection is taken by another program");
        }
        Ok(prepared)
    }

    /// Whether the left button is held.
    fn held(&self) -> Result<bool> {
        Ok(button1(self.conn.query_pointer(self.root)?.reply()?.mask))
    }

    /// Drags `items` until the drop or the cancel (Esc, or released where
    /// files are not taken); `own` is the viewer's window.
    fn drag(&mut self, items: &Items, own: Option<u32>) -> Result<Dropped> {
        if !self.held()? {
            bail!("the button was released before the drag could start");
        }
        self.own = own;
        self.uris = items
            .paths()
            .iter()
            .map(|p| format!("{}\r\n", crate::x11_files::file_uri(p)))
            .collect::<String>()
            .into_bytes();
        let escape = crate::x11_drag::keycode(&self.conn, XK_ESCAPE)?;
        // The keyboard for the drag: Esc comes as an event, and does not reach the
        // viewer's window (nor the remote computer).
        let grabbed = self
            .conn
            .grab_keyboard(false, self.root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?
            .reply()
            .is_ok_and(|r| r.status == GrabStatus::SUCCESS);
        if !grabbed {
            debug!("keyboard not grabbed for the drag: Esc read from its state");
        }
        info!(entries = items.paths().len(), "remote files dragged here");
        let result = self.follow(items, escape, grabbed);
        if grabbed {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            let _ = self.conn.flush();
        }
        if let Ok(dropped) = &result {
            info!(?dropped, "drag of the remote files over");
        }
        result
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        // Let go first (the compositor ends its side of the drag), then the window.
        let owner = self.conn.get_selection_owner(self.atoms.selection).ok().and_then(|c| c.reply().ok());
        if owner.is_some_and(|r| r.owner == self.window) {
            let _ = self.conn.set_selection_owner(x11rb::NONE, self.atoms.selection, x11rb::CURRENT_TIME);
        }
        let _ = self.conn.destroy_window(self.window);
        let _ = self.conn.sync();
    }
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

impl Prepared {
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
                    Release::Ask(position) => self.send(&[position])?,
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
        // The type is named at once, even taken ahead without files yet: Mutter
        // asks for TARGETS as soon as the selection has an owner and keeps that
        // list for the drop (`meta-selection-source-x11.c`). The list itself is
        // there only with files.
        let offered = !self.uris.is_empty();
        let answered = if req.selection != a.selection || req.owner != self.window {
            false
        } else if req.target == a.targets {
            let list = [a.targets, a.uri_list];
            self.conn.change_property32(PropMode::REPLACE, req.requestor, property, AtomEnum::ATOM, &list)?;
            true
        } else if req.target == a.uri_list && offered {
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
        // Asked once more first, then left if it still refuses.
        assert_eq!(x.release(t0), Release::Ask(Out::Position(A, 5, 6)));
        assert_eq!(x.release(t0), Release::Wait);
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
    fn a_refusing_target_is_asked_again_while_the_pointer_is_still() {
        let t0 = Instant::now();
        let mut x = Xdnd::default();
        let mut out = Vec::new();
        x.pointer(Some(A), 1, 1, t0, &mut out);
        x.status(A.window, false, t0, &mut out);
        out.clear();
        // Too soon: nothing.
        x.pointer(Some(A), 1, 1, t0 + ASK_AGAIN / 2, &mut out);
        assert!(out.is_empty());
        x.pointer(Some(A), 1, 1, t0 + ASK_AGAIN, &mut out);
        assert_eq!(out, vec![Out::Position(A, 1, 1)]);
        out.clear();
        // Not again before the answer.
        x.pointer(Some(A), 1, 1, t0 + ASK_AGAIN * 3, &mut out);
        assert!(out.is_empty());
        // Now it takes them: dropped at the release, and no more asking.
        x.status(A.window, true, t0 + ASK_AGAIN * 3, &mut out);
        x.pointer(Some(A), 1, 1, t0 + ASK_AGAIN * 10, &mut out);
        assert!(out.is_empty());
        assert_eq!(x.release(t0 + ASK_AGAIN * 10), Release::Drop(A));
    }

    #[test]
    fn a_target_taking_the_files_only_at_the_release_gets_them() {
        let t0 = Instant::now();
        let mut x = Xdnd::default();
        let mut out = Vec::new();
        x.pointer(Some(A), 5, 6, t0, &mut out);
        x.status(A.window, false, t0, &mut out);
        assert_eq!(x.release(t0), Release::Ask(Out::Position(A, 5, 6)));
        x.status(A.window, true, t0, &mut out);
        assert_eq!(x.release(t0), Release::Drop(A));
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
    fn the_selection_taken_ahead_waits_for_files_while_the_button_is_held() {
        let go = || Slot::Go(Items::Mounted(vec![PathBuf::from("/a")]), Some(7), Box::new(|_| {}));
        // Held, nothing yet: waits, still armed.
        let mut slot = Slot::Armed;
        assert!(matches!(slot.next(true), Next::Wait));
        assert!(matches!(slot, Slot::Armed));
        // Released without files: let go, and closed (a later drag starts afresh).
        assert!(matches!(slot.next(false), Next::Stop));
        assert!(matches!(slot, Slot::Closed));
        assert!(matches!(slot.next(true), Next::Stop));
        // Files: dragged, also when the button was released meanwhile (the
        // drag sees the release itself and ends).
        for held in [true, false] {
            let mut slot = go();
            match slot.next(held) {
                Next::Drag(items, own, _) => {
                    assert_eq!(items.paths(), [PathBuf::from("/a")]);
                    assert_eq!(own, Some(7));
                }
                _ => panic!("files not dragged"),
            }
            assert!(matches!(slot, Slot::Closed));
        }
        // Disarmed (no files, or back inside the window): let go.
        let mut slot = Slot::Disarm;
        assert!(matches!(slot.next(true), Next::Stop));
        assert!(matches!(slot, Slot::Closed));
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
