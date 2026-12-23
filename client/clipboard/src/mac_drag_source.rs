//! macOS: the viewer drags the remote files on this desktop (A15 b).
//!
//! The pointer left the viewer's window with the left button held over remote
//! files (the agent named them, `DragOut`): from there the window starts an
//! AppKit drag session (`-[NSView beginDraggingSessionWithItems:event:source:]`)
//! with one `NSFilePromiseProvider` per top-level file or folder, Apple's way to
//! drag files that do not exist yet. Finder (or any app taking file promises)
//! asks for them only at the drop, naming the folder: each promise is then
//! written there through the same requests as a paste (`ClipboardFileRequest` /
//! `FileChunk`, `mac_files::fill`), a folder with all it holds and the other
//! side's times. A drag cancelled (Esc) or released where nothing takes files
//! asks for nothing and fetches nothing.
//!
//! - The writes run on an operation queue of ours
//!   (`operationQueueForFilePromiseProvider:`), never on the main thread: the
//!   default queue is the main one, and a write blocks until the file is there.
//! - The session needs a mouse event: the window's current one when it is the
//!   held button's (`LeftMouseDown`/`LeftMouseDragged`), else one made as
//!   Electron does for `webContents.startDrag` (`drag_util_mac.mm`): a
//!   `LeftMouseDragged` at the pointer in the window.
//! - A promise's delegate is weak (`NSFilePromiseProvider.delegate`): the
//!   delegates are kept here until written (or the drag ended without a drop).
//! - The session takes the mouse until the drop: the window does not get the
//!   release of the button. The end of the drag is told to the caller (`done`),
//!   which sends the release to the agent itself.
//! - Dropped back on the viewer's own window: refused (`NSDragOperationNone`
//!   inside the application), nothing happens.
//! - Esc: AppKit's drag session does not take it (Finder cancels its own drags
//!   itself), so the viewer's window passes it to [`cancel`], and a global
//!   monitor catches it while another app has the keyboard (a drag started in
//!   the window without making the viewer active). The drag then allows no
//!   operation (asked again when the pointer moves: the icons slide back at the
//!   release), and a promise asked for anyway (released without moving: AppKit
//!   does not ask again) is refused with `NSUserCancelledError`, about which
//!   Finder says nothing: nothing is written. Posting a release to end the
//!   session at once was tried: the session does not take it.
//! - The names: Finder's destination URL holds the promised name decomposed
//!   (form D); the file is written under the other side's name as it is (form C
//!   from Windows, Linux and Finder), the same entry for the file system.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource,
    NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSFilePromiseProvider,
    NSFilePromiseProviderDelegate, NSImage, NSView, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSCocoaErrorDomain, NSError, NSObject, NSObjectProtocol, NSOperationQueue, NSPoint,
    NSProcessInfo, NSRect, NSSize, NSString, NSURL,
};
use tracing::{debug, info, warn};

use crate::share::RemoteFiles;

/// How long after a drag Esc is still taken for it (see [`dragging`]).
const ESC_AFTER: Duration = Duration::from_millis(500);
/// Side of the dragged icons, in points.
const ICON: f64 = 32.0;
/// A promise not written this long after its drop is let go.
const KEEP_UNWRITTEN: Duration = Duration::from_secs(3600);
/// `NSFileWriteUnknownError`.
const WRITE_ERROR: isize = 512;
/// `NSUserCancelledError`: Finder says nothing about it.
const CANCELLED_ERROR: isize = 3072;
/// The virtual key code of Esc.
const ESC_KEY: u16 = 53;

/// How a drag of the remote files here ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// Dropped where files are taken (they are being copied there).
    Copied,
    /// Cancelled (Esc), or dropped where nothing is taken.
    Nothing,
}

static DRAGGING: AtomicBool = AtomicBool::new(false);
static ENDED: Mutex<Option<Instant>> = Mutex::new(None);
/// The running drag's "cancelled" flag, shared with its source and promises.
static CANCEL: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// A drag of the remote files is running, or ended a moment ago: Esc is the
/// drag's, not the remote computer's.
pub fn dragging() -> bool {
    DRAGGING.load(Ordering::Acquire) || ENDED.lock().expect("ended").is_some_and(|t| t.elapsed() < ESC_AFTER)
}

/// Esc during a drag of the remote files (main thread): the drag allows no
/// operation from now on and nothing is fetched, whatever the drop. Whether a
/// drag was running.
pub fn cancel() -> bool {
    let Some(flag) = CANCEL.lock().expect("cancel").clone() else { return false };
    if flag.swap(true, Ordering::AcqRel) {
        return true;
    }
    info!("drag of the remote files cancelled (Esc)");
    true
}

/// What is kept alive for the drags (main thread only).
#[derive(Default)]
struct Kept {
    /// The running drag's source.
    source: Option<Retained<Source>>,
    /// The global monitor of Esc while the running drag lasts.
    monitor: Option<Retained<AnyObject>>,
    /// Promises of the running drag, and of dropped drags not written yet.
    promises: Vec<(Retained<Promise>, Keep)>,
}

/// Why a promise is kept.
#[derive(Clone, Copy)]
enum Keep {
    /// Its drag is running.
    Running,
    /// Its drag was dropped then: the drop target may still ask for it.
    Dropped(Instant),
    /// Its drag ended without a drop: nobody will ask.
    Cancelled,
}

impl Keep {
    /// Whether a promise in `state` is still needed at `now`.
    fn needed(self, state: u8, now: Instant) -> bool {
        match self {
            Keep::Running => true,
            Keep::Dropped(at) => state != DONE && now.duration_since(at) < KEEP_UNWRITTEN,
            Keep::Cancelled => state == WRITING,
        }
    }
}

thread_local! {
    static KEPT: RefCell<Kept> = RefCell::new(Kept::default());
}

/// Drags `files` (the other side's) from the pointer, the left button held, in
/// the window of `view` (an `NSView*`, the viewer's content view). To be called
/// on the main thread; returns at once, the drag runs in the window's event
/// loop; `done` is called on the main thread when it ends.
pub fn start(files: RemoteFiles, view: *mut c_void, done: impl FnOnce(Dropped) + 'static) -> Result<()> {
    let mtm = MainThreadMarker::new().context("drags start on the main thread")?;
    if NSEvent::pressedMouseButtons() & 1 == 0 {
        bail!("the button was released before the drag could start");
    }
    if DRAGGING.swap(true, Ordering::AcqRel) {
        bail!("a drag of remote files is already running");
    }
    let result = begin(mtm, files, view, Box::new(done));
    if result.is_err() {
        DRAGGING.store(false, Ordering::Release);
    }
    result
}

fn begin(
    mtm: MainThreadMarker,
    files: RemoteFiles,
    view: *mut c_void,
    done: DoneFn,
) -> Result<()> {
    // SAFETY: the caller's NSView pointer, alive while its window is.
    let view: &NSView = unsafe { view.cast::<NSView>().as_ref() }.context("no view")?;
    let window = view.window().context("the view has no window")?;
    let entries = top_level(&files);
    if entries.is_empty() {
        bail!("nothing to drag");
    }
    let at = view.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
    let queue = write_queue();
    let cancelled = Arc::new(AtomicBool::new(false));
    let workspace = NSWorkspace::sharedWorkspace();
    let mut items = Vec::new();
    let mut promises = Vec::new();
    for (n, &(index, ref name, dir)) in entries.iter().enumerate() {
        let promise = Promise::new(files.clone(), index, name.clone(), queue.clone(), cancelled.clone());
        let kind = NSString::from_str(if dir { "public.folder" } else { "public.data" });
        let provider = NSFilePromiseProvider::initWithFileType_delegate(
            NSFilePromiseProvider::alloc(),
            &kind,
            ProtocolObject::from_ref(&*promise),
        );
        let item = NSDraggingItem::initWithPasteboardWriter(
            NSDraggingItem::alloc(),
            ProtocolObject::from_ref(&*provider),
        );
        let icon = icon_for(&workspace, name, dir);
        // A small pile under the pointer.
        let offset = (n.min(4) as f64) * 3.0;
        let frame = NSRect::new(
            NSPoint::new(at.x - ICON / 2.0 + offset, at.y - ICON / 2.0 - offset),
            NSSize::new(ICON, ICON),
        );
        // SAFETY: an NSImage as the item's contents.
        unsafe { item.setDraggingFrame_contents(frame, Some(&icon)) };
        items.push(item);
        promises.push(promise);
    }
    let event = drag_event(mtm, &window)?;
    let source = Source::new(mtm, done, cancelled.clone());
    let items = NSArray::from_retained_slice(&items);
    let monitor = esc_monitor();
    KEPT.with_borrow_mut(|kept| {
        let now = Instant::now();
        // Promises of earlier drags already written, or never asked for, go.
        kept.promises.retain(|(p, keep)| keep.needed(p.ivars().state.load(Ordering::Acquire), now));
        kept.promises.extend(promises.into_iter().map(|p| (p, Keep::Running)));
        kept.source = Some(source.clone());
        kept.monitor = monitor;
    });
    *CANCEL.lock().expect("cancel") = Some(cancelled);
    let session: Retained<NSDraggingSession> =
        view.beginDraggingSessionWithItems_event_source(&items, &event, ProtocolObject::from_ref(&*source));
    session.setAnimatesToStartingPositionsOnCancelOrFail(true);
    info!(entries = entries.len(), "remote files dragged here");
    Ok(())
}

/// Esc while another app has the keyboard: a global monitor (it sees the keys
/// only when the app may watch them, Accessibility; else nothing comes).
fn esc_monitor() -> Option<Retained<AnyObject>> {
    let block = block2::RcBlock::new(|event: NonNull<NSEvent>| {
        // SAFETY: AppKit's event, alive during the call.
        if unsafe { event.as_ref() }.keyCode() == ESC_KEY {
            cancel();
        }
    });
    // The block is copied by AppKit; called on the main thread.
    NSEvent::addGlobalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block)
}

/// The top-level entries of `files`: index, name and whether a folder.
fn top_level(files: &RemoteFiles) -> Vec<(usize, String, bool)> {
    files
        .files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let rel = crate::list::safe_relative(&file.path)?;
            (rel.components().count() == 1).then(|| (index, rel.to_string_lossy().into_owned(), file.dir))
        })
        .collect()
}

/// The icon Finder shows for such an entry.
fn icon_for(workspace: &NSWorkspace, name: &str, dir: bool) -> Retained<NSImage> {
    let kind = if dir {
        "public.folder".to_owned()
    } else {
        Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("public.data").to_owned()
    };
    // `iconForFileType:` takes an extension or a type identifier (deprecated
    // for `iconForContentType:`, which would need UniformTypeIdentifiers).
    // SAFETY: a string argument, an NSImage returned.
    unsafe { msg_send![workspace, iconForFileType: &*NSString::from_str(&kind)] }
}

/// The mouse event the session starts from: the window's current one when it
/// is the held button's in this window, else one made at the pointer (as
/// Electron's `startDrag`).
fn drag_event(mtm: MainThreadMarker, window: &objc2_app_kit::NSWindow) -> Result<Retained<NSEvent>> {
    let app = NSApplication::sharedApplication(mtm);
    let current = app.currentEvent();
    if let Some(event) = &current
        && matches!(event.r#type(), NSEventType::LeftMouseDragged | NSEventType::LeftMouseDown)
        && event.windowNumber() == window.windowNumber()
    {
        return Ok(event.clone());
    }
    let time = current.map_or_else(|| NSProcessInfo::processInfo().systemUptime(), |e| e.timestamp());
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        NSEventType::LeftMouseDragged,
        window.mouseLocationOutsideOfEventStream(),
        NSEventModifierFlags::empty(),
        time,
        window.windowNumber(),
        None,
        0,
        1,
        1.0,
    )
    .context("no mouse event for the drag")
}

/// The queue the promises are written on (one at a time per drop is not
/// needed: Finder asks for each item, they are fetched side by side).
fn write_queue() -> Retained<NSOperationQueue> {
    struct Queue(Retained<NSOperationQueue>);
    // SAFETY: NSOperationQueue is thread-safe.
    unsafe impl Send for Queue {}
    unsafe impl Sync for Queue {}
    static QUEUE: OnceLock<Queue> = OnceLock::new();
    QUEUE
        .get_or_init(|| {
            let queue = NSOperationQueue::new();
            queue.setName(Some(&NSString::from_str("com.nuvirahub.drag-out")));
            queue.setMaxConcurrentOperationCount(4);
            Queue(queue)
        })
        .0
        .clone()
}

/// Told once how the drag ended.
type DoneFn = Box<dyn FnOnce(Dropped)>;

struct SourceIvars {
    done: RefCell<Option<DoneFn>>,
    cancelled: Arc<AtomicBool>,
}

// The drag's source: copy out of the app only, the end told to `done`.
define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NuviraDragOutSource"]
    #[ivars = SourceIvars]
    struct Source;

    unsafe impl NSObjectProtocol for Source {}

    unsafe impl NSDraggingSource for Source {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operation_mask(
            &self,
            _session: &NSDraggingSession,
            context: NSDraggingContext,
        ) -> NSDragOperation {
            if self.ivars().cancelled.load(Ordering::Acquire) {
                return NSDragOperation::None;
            }
            operations(context)
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, _at: NSPoint, operation: NSDragOperation) {
            let cancelled = self.ivars().cancelled.load(Ordering::Acquire);
            let dropped = if operation.is_empty() || cancelled { Dropped::Nothing } else { Dropped::Copied };
            info!(?dropped, operation = operation.0, cancelled, "drag of the remote files over");
            *ENDED.lock().expect("ended") = Some(Instant::now());
            *CANCEL.lock().expect("cancel") = None;
            DRAGGING.store(false, Ordering::Release);
            KEPT.with_borrow_mut(|kept| {
                let now = Instant::now();
                for (_, keep) in &mut kept.promises {
                    if matches!(keep, Keep::Running) {
                        *keep = if dropped == Dropped::Copied { Keep::Dropped(now) } else { Keep::Cancelled };
                    }
                }
                kept.source = None;
                if let Some(monitor) = kept.monitor.take() {
                    // SAFETY: a monitor returned by addGlobalMonitor..., removed once.
                    unsafe { NSEvent::removeMonitor(&monitor) };
                }
            });
            if let Some(done) = self.ivars().done.borrow_mut().take() {
                done(dropped);
            }
        }
    }
);

impl Source {
    fn new(mtm: MainThreadMarker, done: DoneFn, cancelled: Arc<AtomicBool>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(SourceIvars { done: RefCell::new(Some(done)), cancelled });
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

/// What the drag allows: copies out of the app, nothing on its own windows.
fn operations(context: NSDraggingContext) -> NSDragOperation {
    if context == NSDraggingContext::OutsideApplication {
        NSDragOperation::Copy
    } else {
        NSDragOperation::None
    }
}

/// A promise's state.
const WAITING: u8 = 0;
const WRITING: u8 = 1;
const DONE: u8 = 2;

struct PromiseIvars {
    files: RemoteFiles,
    index: usize,
    name: String,
    queue: Retained<NSOperationQueue>,
    state: AtomicU8,
    /// Its drag was cancelled (Esc): nothing is written.
    cancelled: Arc<AtomicBool>,
}

// One promised file or folder: its name, and its contents written where it is
// dropped.
define_class!(
    #[unsafe(super(NSObject))]
    #[name = "NuviraDragOutPromise"]
    #[ivars = PromiseIvars]
    struct Promise;

    unsafe impl NSObjectProtocol for Promise {}

    unsafe impl NSFilePromiseProviderDelegate for Promise {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name(&self, _provider: &NSFilePromiseProvider, _kind: &NSString) -> Retained<NSString> {
            NSString::from_str(&self.ivars().name)
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write_promise(
            &self,
            _provider: &NSFilePromiseProvider,
            url: &NSURL,
            completion: &block2::DynBlock<dyn Fn(*mut NSError)>,
        ) {
            // Kept alive while written, whatever happens to the drag meanwhile.
            let _this = self.retain();
            let ivars = self.ivars();
            if ivars.cancelled.load(Ordering::Acquire) {
                info!(name = %ivars.name, "dragged files not written: the drag was cancelled");
                ivars.state.store(DONE, Ordering::Release);
                // SAFETY: an error of the Cocoa domain, without user info.
                let error = unsafe {
                    NSError::errorWithDomain_code_userInfo(NSCocoaErrorDomain, CANCELLED_ERROR, None)
                };
                completion.call((Retained::as_ptr(&error).cast_mut(),));
                return;
            }
            ivars.state.store(WRITING, Ordering::Release);
            let result = url
                .path()
                .map(|p| as_named(Path::new(&p.to_string()), &ivars.name))
                .context("not a file URL")
                .and_then(|path| write(&ivars.files, ivars.index, &path));
            ivars.state.store(DONE, Ordering::Release);
            match result {
                Ok(path) => {
                    info!(path = %path.display(), "dragged files received");
                    completion.call((std::ptr::null_mut(),));
                }
                Err(e) => {
                    warn!(name = %ivars.name, "dragged files not received: {e:#}");
                    // SAFETY: an error of the Cocoa domain, without user info.
                    let error = unsafe {
                        NSError::errorWithDomain_code_userInfo(NSCocoaErrorDomain, WRITE_ERROR, None)
                    };
                    completion.call((Retained::as_ptr(&error).cast_mut(),));
                }
            }
        }

        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn operation_queue(&self, _provider: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            self.ivars().queue.clone()
        }
    }
);

impl Promise {
    fn new(
        files: RemoteFiles,
        index: usize,
        name: String,
        queue: Retained<NSOperationQueue>,
        cancelled: Arc<AtomicBool>,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(PromiseIvars {
            files,
            index,
            name,
            queue,
            state: AtomicU8::new(WAITING),
            cancelled,
        });
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

/// `path` (Finder's destination for the promise `name`) with `name` as the other
/// side has it when the two differ only in Unicode form (Finder decomposes it).
/// A name of Finder's own ("name 2" beside an entry of the same name) is kept,
/// composed when the other side's name is: Finder decomposes it too (rented Mac,
/// 2026-12-23: "cartella è 2" arrived decomposed, its inner names composed).
fn as_named(path: &Path, name: &str) -> PathBuf {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(asked) if asked != name && crate::mac_files::nfc(asked) == crate::mac_files::nfc(name) => {
            path.with_file_name(name)
        }
        Some(asked) if crate::mac_files::nfc(name) == name && crate::mac_files::nfc(asked) != asked => {
            path.with_file_name(crate::mac_files::nfc(asked))
        }
        _ => path.to_path_buf(),
    }
}

/// Writes entry `index` at `path` (where the drop asked for it), or beside it
/// under a free name when something is already there; the path written.
fn write(files: &RemoteFiles, index: usize, path: &Path) -> Result<PathBuf> {
    let entry = files.files.get(index).context("no such entry")?;
    let path = free_path(path);
    debug!(path = %path.display(), dir = entry.dir, "a dragged entry is asked for");
    if entry.dir {
        std::fs::create_dir(&path).with_context(|| format!("creating {}", path.display()))?;
    }
    crate::mac_files::fill(files, index, &path)?;
    Ok(path)
}

/// `path`, or Finder's "name 2", "name 3"... form of it when taken: a drop
/// never replaces what is there.
fn free_path(path: &Path) -> PathBuf {
    if std::fs::symlink_metadata(path).is_err() {
        return path.to_path_buf();
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let parent = path.parent().unwrap_or(Path::new("/"));
    (2..10_000)
        .map(|n| parent.join(numbered(&name, n)))
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .unwrap_or_else(|| path.to_path_buf())
}

/// `name` with Finder's number `n`: before the extension ("a 2.txt"), at the
/// end without one or for a name starting with a dot (".profile 2").
fn numbered(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} {n}{}", &name[..dot], &name[dot..]),
        _ => format!("{name} {n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_promised_name_keeps_the_other_sides_form() {
        let dir = Path::new("/tmp/drop");
        // Finder asks for "perché" decomposed: written as the other side has it.
        assert_eq!(as_named(&dir.join("perche\u{301}.txt"), "perch\u{e9}.txt"), dir.join("perch\u{e9}.txt"));
        assert_eq!(as_named(&dir.join("perch\u{e9}.txt"), "perch\u{e9}.txt"), dir.join("perch\u{e9}.txt"));
        // Another name (Finder's own "name 2", a rename): Finder's is kept.
        assert_eq!(as_named(&dir.join("a 2.txt"), "a.txt"), dir.join("a 2.txt"));
        // Finder's "name 2" decomposed: composed as the other side's name is.
        assert_eq!(as_named(&dir.join("perche\u{301} 2.txt"), "perch\u{e9}.txt"), dir.join("perch\u{e9} 2.txt"));
        // The other side's name decomposed: Finder's name is kept as it is.
        assert_eq!(as_named(&dir.join("perche\u{301} 2.txt"), "perche\u{301}.txt"), dir.join("perche\u{301} 2.txt"));
    }
    use nuvira_proto::v1::ClipboardFile;

    #[test]
    fn only_top_level_entries_are_promised() {
        let file = |path: &str, dir| ClipboardFile { path: path.into(), size: 0, dir, modified: 0 };
        let files = RemoteFiles::new(
            vec![
                file("cartella è", true),
                file("cartella è/sotto ù/a.txt", false),
                file("日本.txt", false),
                file("../x", false),
            ],
            |_, _| tokio::sync::mpsc::channel(1).1,
        );
        assert_eq!(
            top_level(&files),
            // `safe_relative` drops "..": the entry lands as "x" inside the drop folder.
            vec![
                (0, "cartella è".to_owned(), true),
                (2, "日本.txt".to_owned(), false),
                (3, "x".to_owned(), false)
            ]
        );
    }

    #[test]
    fn names_already_taken_get_a_number() {
        assert_eq!(numbered("a b.txt", 2), "a b 2.txt");
        assert_eq!(numbered("photos", 3), "photos 3");
        assert_eq!(numbered(".profile", 2), ".profile 2");
        let dir = std::env::temp_dir().join(format!("nuvira-free-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_path(&dir.join("a.txt")), dir.join("a.txt"));
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        std::fs::write(dir.join("a 2.txt"), b"x").unwrap();
        assert_eq!(free_path(&dir.join("a.txt")), dir.join("a 3.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn promises_are_kept_until_written() {
        let now = Instant::now();
        assert!(Keep::Running.needed(WAITING, now));
        assert!(Keep::Dropped(now).needed(WAITING, now));
        assert!(Keep::Dropped(now).needed(WRITING, now));
        assert!(!Keep::Dropped(now).needed(DONE, now));
        assert!(!Keep::Dropped(now).needed(WAITING, now + KEEP_UNWRITTEN));
        assert!(!Keep::Cancelled.needed(WAITING, now));
    }

    #[test]
    fn copies_out_of_the_app_only() {
        assert_eq!(operations(NSDraggingContext::OutsideApplication), NSDragOperation::Copy);
        assert_eq!(operations(NSDraggingContext::WithinApplication), NSDragOperation::None);
    }
}
