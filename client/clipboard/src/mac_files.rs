//! macOS: the other side's files on the pasteboard, fetched when Finder pastes them.
//!
//! Finder does not paste file promises (`NSFilePromiseProvider` is for drag and
//! drop only), and a pasteboard data provider must hand its data over on the
//! main thread, synchronously, while Finder waits. So, as RustDesk does, the
//! pasteboard gets real files: empty placeholders with the copied names, in a
//! folder of ours. Finder pastes them as it would any file (with its own "Keep
//! both / Replace" questions), and an FSEvents stream on the home folder and
//! `/Volumes` spots the copies: each placeholder carries an extended attribute
//! (`com.nuvirahub.paste`, a token of this offer and the entry's index) that
//! Finder copies with it. The pasted placeholder is then filled with the
//! file's contents, or, for a folder, with what it holds; the attribute is
//! removed at the end. Pasting again elsewhere fills that copy too.
//!
//! Pasted into a folder macOS protects (Desktop, Documents, Downloads, iCloud
//! Drive, other volumes), the first look at the copy brings up macOS's "would
//! like to access files in your ... folder" question. With "Don't Allow" the
//! attribute cannot be read: a new entry with the name of one of the offered
//! ones is then taken for the refused copy, removed if it can be (an empty
//! folder or file), and the other side is told ([`RemoteFiles::refused`]).
//!
//! Only events whose name is one of the offered entries' (or Finder's "Keep
//! Both" form of it) are looked at: reading the attribute of any other file
//! of the home folder ran into macOS's privacy protection, whose question
//! ("would like to access data from other apps" for another app's container,
//! files in Desktop or Documents) waits for the person at the Mac with the
//! event queue held: every paste stayed an empty placeholder until it was
//! answered (rented Mac, macOS 26, 2026-12-16).
//!
//! Nothing here needs the main thread or a run loop: the pasteboard is written
//! with the file URLs at once, and the events come on a dispatch queue.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use core_foundation::array::CFArray;
use core_foundation::base::TCFType;
use core_foundation::string::{CFString, CFStringRef};
use tracing::{debug, info, warn};

use crate::share::{RemoteFiles, fetch_to_file};

/// The extended attribute that marks a placeholder (and Finder's copies of it).
const MARK: &str = "com.nuvirahub.paste";
/// The events of one refused paste come within this time; a paste on the same
/// path after it (Finder's "Replace") is reported again.
const REFUSED_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

// FSEvents (CoreServices), from FSEvents.h.
type StreamRef = *mut c_void;
type Callback = extern "C" fn(StreamRef, *mut c_void, usize, *mut c_void, *const u32, *const u64);

#[repr(C)]
struct StreamContext {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

const SINCE_NOW: u64 = u64::MAX;
const CREATE_NO_DEFER: u32 = 0x02;
const CREATE_IGNORE_SELF: u32 = 0x08;
const CREATE_FILE_EVENTS: u32 = 0x10;
const ITEM_CREATED: u32 = 0x100;
const ITEM_RENAMED: u32 = 0x800;
const ITEM_XATTR_MOD: u32 = 0x8000;
const ITEM_IS_FILE: u32 = 0x1_0000;
const ITEM_IS_DIR: u32 = 0x2_0000;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: *const c_void,
        callback: Callback,
        context: *const StreamContext,
        paths: *const c_void,
        since: u64,
        latency: f64,
        flags: u32,
    ) -> StreamRef;
    fn FSEventStreamSetDispatchQueue(stream: StreamRef, queue: *mut c_void);
    fn FSEventStreamStart(stream: StreamRef) -> u8;
    fn FSEventStreamStop(stream: StreamRef);
    fn FSEventStreamInvalidate(stream: StreamRef);
    fn FSEventStreamRelease(stream: StreamRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateMutableCopy(
        allocator: *const c_void,
        max_length: isize,
        string: CFStringRef,
    ) -> *mut c_void;
    fn CFStringNormalize(string: *mut c_void, form: isize);
}

/// `kCFStringNormalizationFormC`.
const NORMALIZATION_FORM_C: isize = 2;

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
}

/// The files offered now.
struct Offer {
    token: String,
    files: RemoteFiles,
    /// Placeholders of this offer (not watched for: they are ours).
    dir: PathBuf,
    /// The top-level entries, in Unicode form C ([`nfc`]): name, folder and
    /// index in `files`.
    top: Vec<(String, bool, usize)>,
}

impl Offer {
    /// The offered top-level entry `name` (as an event names it) is a pasted copy of.
    fn entry_named(&self, name: &str) -> Option<usize> {
        let name = nfc(name);
        self.top.iter().find(|(entry, dir, _)| pasted_name_of(&name, entry, *dir)).map(|&(_, _, index)| index)
    }
}

#[derive(Default)]
struct Shared {
    offer: Option<Offer>,
    /// Pasted copies already being filled, by path and inode (the same copy
    /// gives several events; a copy pasted again over it is a new inode).
    filling: HashSet<(PathBuf, u64)>,
    /// Copies the system did not let us open, when they were reported (per
    /// offer): one paste gives several events, a paste again later is told again.
    refused: HashMap<PathBuf, std::time::Instant>,
}

/// The pasteboard side of the other side's files, for the clipboard thread.
pub(crate) struct MacOffer {
    shared: Arc<Mutex<Shared>>,
    stream: StreamRef,
    queue: *mut c_void,
    /// Raw `Arc` given to the stream as its info.
    info: *const Mutex<Shared>,
    root: PathBuf,
    generation: u32,
}

// SAFETY: the stream and queue are only started and stopped from the owner;
// FSEvents calls back on its queue with `info`, an `Arc` kept alive until the
// stream is invalidated.
unsafe impl Send for MacOffer {}

impl MacOffer {
    pub(crate) fn spawn() -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let mut watched = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            watched.push(CFString::new(&Path::new(&home).to_string_lossy()));
        }
        watched.push(CFString::new("/Volumes"));
        let paths = CFArray::from_CFTypes(&watched);
        let info = Arc::into_raw(shared.clone());
        let context = StreamContext {
            version: 0,
            info: info as *mut c_void,
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };
        // SAFETY: FSEvents API as documented; the context is copied by the
        // call, the paths array retained by it. The queue is serial.
        let (stream, queue) = unsafe {
            let stream = FSEventStreamCreate(
                std::ptr::null(),
                on_events,
                &context,
                paths.as_concrete_TypeRef() as *const c_void,
                SINCE_NOW,
                0.2,
                CREATE_NO_DEFER | CREATE_IGNORE_SELF | CREATE_FILE_EVENTS,
            );
            if stream.is_null() {
                drop(Arc::from_raw(info));
                anyhow::bail!("file events not available");
            }
            let queue = dispatch_queue_create(c"com.nuvirahub.paste".as_ptr(), std::ptr::null());
            FSEventStreamSetDispatchQueue(stream, queue);
            if FSEventStreamStart(stream) == 0 {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
                drop(Arc::from_raw(info));
                anyhow::bail!("file events not started");
            }
            (stream, queue)
        };
        Ok(Self { shared, stream, queue, info, root: paste_root(), generation: 0 })
    }

    /// Placeholders for `files`, ready to go on the pasteboard: the top-level
    /// entries' paths.
    pub(crate) fn set(&mut self, files: RemoteFiles) -> Result<Vec<PathBuf>> {
        self.generation += 1;
        let dir = self.root.join(self.generation.to_string());
        let _ = std::fs::remove_dir_all(&self.root);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let token = new_token();
        let mut top = Vec::new();
        let mut names = Vec::new();
        for (index, file) in files.files.iter().enumerate() {
            let Some(rel) = crate::list::safe_relative(&file.path) else { continue };
            if rel.components().count() != 1 {
                continue;
            }
            let path = dir.join(&rel);
            if file.dir {
                std::fs::create_dir(&path)?;
            } else {
                std::fs::File::create(&path)?;
            }
            set_mark(&path, &format!("{token}/{index}"))?;
            top.push(path);
            // The placeholder's name (cleaned), which the pasted copy has.
            names.push((nfc(&rel.to_string_lossy()), file.dir, index));
        }
        debug!(entries = files.files.len(), top = top.len(), "files of the other side on the pasteboard");
        let mut shared = self.shared.lock().expect("paste state");
        shared.offer = Some(Offer { token, files, dir, top: names });
        shared.refused.clear();
        Ok(top)
    }
}

impl Drop for MacOffer {
    fn drop(&mut self) {
        // SAFETY: the stream made in spawn, stopped and released once; after
        // invalidation no callback runs, so the info Arc can go.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
            drop(Arc::from_raw(self.info));
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

extern "C" fn on_events(
    _stream: StreamRef,
    info: *mut c_void,
    count: usize,
    paths: *mut c_void,
    flags: *const u32,
    _ids: *const u64,
) {
    // SAFETY: info is the Arc<Mutex<Shared>> given in spawn, alive while the
    // stream runs; without kFSEventStreamCreateFlagUseCFTypes the paths are
    // `count` C strings and the flags `count` values.
    let (shared, paths, flags) = unsafe {
        let shared = &*(info as *const Mutex<Shared>);
        let paths = std::slice::from_raw_parts(paths as *const *const c_char, count);
        let flags = std::slice::from_raw_parts(flags, count);
        (shared, paths, flags)
    };
    for (&path, &flag) in paths.iter().zip(flags) {
        if flag & (ITEM_CREATED | ITEM_RENAMED | ITEM_XATTR_MOD) == 0 || flag & (ITEM_IS_FILE | ITEM_IS_DIR) == 0 {
            continue;
        }
        // SAFETY: a C string of the event, valid during the callback.
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(unsafe { CStr::from_ptr(path) }.to_bytes()));
        if may_be_pasted(shared, &path) {
            pasted(shared, path, flag);
        }
    }
}

/// Whether an event's entry can be a pasted placeholder, told without touching
/// it: its name is an offered one, outside our own folder and other apps'
/// containers. Anything else is left alone, since even reading its attribute
/// may bring up a privacy question at the Mac (see the module's notes).
fn may_be_pasted(shared: &Mutex<Shared>, path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    let state = shared.lock().expect("paste state");
    let Some(offer) = state.offer.as_ref() else { return false };
    !path.starts_with(&offer.dir) && !in_app_container(path) && offer.entry_named(name).is_some()
}

/// Other apps' data (`~/Library/Containers`, `~/Library/Group Containers`):
/// Finder does not paste there, and macOS asks before letting anyone in.
fn in_app_container(path: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return false };
    ["Library/Containers", "Library/Group Containers"].iter().any(|c| path.starts_with(home.join(c)))
}

/// `name` in Unicode normalization form C. Names come from the other side as
/// they are there (form C from Windows and Linux), while a path from the file
/// system or Finder can be decomposed ("e" + U+0301 for "é").
pub(crate) fn nfc(name: &str) -> String {
    if name.is_ascii() {
        return name.to_owned();
    }
    let string = CFString::new(name);
    // SAFETY: a mutable copy owned here (create rule), normalised in place.
    unsafe {
        let copy = CFStringCreateMutableCopy(std::ptr::null(), 0, string.as_concrete_TypeRef());
        if copy.is_null() {
            return name.to_owned();
        }
        CFStringNormalize(copy, NORMALIZATION_FORM_C);
        CFString::wrap_under_create_rule(copy as CFStringRef).to_string()
    }
}

/// A file created or changed: a copy of one of our placeholders gets filled.
fn pasted(shared: &Mutex<Shared>, path: PathBuf, flag: u32) {
    let mark = match read_mark(&path) {
        Ok(Some(mark)) => mark,
        Ok(None) => return,
        Err(e) if denied(&e) => return refused(shared, path, flag, e),
        Err(_) => return,
    };
    let mut state = shared.lock().expect("paste state");
    let Some(offer) = state.offer.as_ref() else { return };
    if path.starts_with(&offer.dir) {
        return;
    }
    let Some(index) = mark.strip_prefix(&format!("{}/", offer.token)).and_then(|i| i.parse::<usize>().ok()) else {
        // A placeholder of an earlier offer, pasted afterwards: nothing to fill it with.
        return;
    };
    let files = offer.files.clone();
    let Ok(meta) = std::fs::symlink_metadata(&path) else { return };
    if !state.filling.insert((path.clone(), std::os::unix::fs::MetadataExt::ino(&meta))) {
        return;
    }
    std::thread::spawn(move || {
        info!(path = %path.display(), "files of the other side pasted");
        match fill(&files, index, &path) {
            Ok(()) => info!(path = %path.display(), "pasted files received"),
            Err(e) => warn!(path = %path.display(), "pasted files not received: {e:#}"),
        }
        let _ = remove_mark(&path);
    });
}

/// The system refused access to a new entry (macOS's privacy protection of
/// Desktop, Documents...): when it bears the name of one of the offered entries
/// it is taken for our placeholder pasted there. It is removed when it can be
/// (only as an empty folder or an empty file) and the other side is told, once a paste.
fn refused(shared: &Mutex<Shared>, path: PathBuf, flag: u32, error: std::io::Error) {
    if flag & ITEM_CREATED == 0 {
        return;
    }
    let mut state = shared.lock().expect("paste state");
    let Some(offer) = state.offer.as_ref() else { return };
    if path.starts_with(&offer.dir) {
        return;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return };
    let Some(entry) = offer.entry_named(name).and_then(|index| offer.files.files.get(index)) else {
        return;
    };
    let (dir, entry_name, files) = (entry.dir, entry.path.clone(), offer.files.clone());
    let now = std::time::Instant::now();
    if state.refused.get(&path).is_some_and(|&at| now.duration_since(at) < REFUSED_AGAIN_AFTER) {
        return;
    }
    state.refused.insert(path.clone(), now);
    drop(state);
    let dir = dir || flag & ITEM_IS_DIR != 0;
    let removed = if dir {
        // rmdir: only an empty folder goes.
        std::fs::remove_dir(&path)
    } else {
        std::fs::symlink_metadata(&path).and_then(|m| {
            if m.len() == 0 { std::fs::remove_file(&path) } else { Err(std::io::Error::other("not empty")) }
        })
    };
    let reason = refused_reason(&path);
    match &removed {
        Ok(()) => {
            warn!(path = %path.display(), reason, "pasted files not received: access refused ({error}), placeholder removed")
        }
        Err(e) => warn!(
            path = %path.display(),
            reason,
            "pasted files not received: access refused ({error}), placeholder not removed: {e}"
        ),
    }
    let reason = if removed.is_ok() { reason.to_owned() } else { format!("{reason}_left") };
    files.refused(&entry_name, &reason);
}

/// Whether `name` is the entry `entry` (a top-level name) as Finder pasted it:
/// the same name, or with Finder's " 2", " 3"... of "Keep Both" (before the
/// extension of a file).
fn pasted_name_of(name: &str, entry: &str, dir: bool) -> bool {
    if name == entry {
        return true;
    }
    let (stem, ext) = match entry.rfind('.') {
        Some(dot) if !dir && dot > 0 => entry.split_at(dot),
        _ => (entry, ""),
    };
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_suffix(ext))
        .and_then(|number| number.strip_prefix(' '))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The `@key` that tells the other side which folder the Mac kept closed.
fn refused_reason(path: &Path) -> &'static str {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let under = |folder: &str| !home.as_os_str().is_empty() && path.starts_with(home.join(folder));
    if under("Desktop") {
        "@agent.paste_refused_desktop"
    } else if under("Documents") {
        "@agent.paste_refused_documents"
    } else if under("Downloads") {
        "@agent.paste_refused_downloads"
    } else {
        "@agent.paste_refused"
    }
}

/// An error of macOS's privacy protection (or of plain permissions).
fn denied(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES))
}

/// Fills the pasted copy of entry `index` (a file, or a folder and all it
/// holds); also a dragged entry dropped there (`mac_drag_source`).
pub(crate) fn fill(files: &RemoteFiles, index: usize, pasted: &Path) -> Result<()> {
    let entry = files.files.get(index).context("no such entry")?;
    let top = crate::list::safe_relative(&entry.path).context("bad name")?;
    if !entry.dir {
        return fetch_file(files, index, pasted);
    }
    // The folders get their times once everything is in them (writing a file
    // changes its folder's time), the deepest first.
    let mut folders = vec![(pasted.to_path_buf(), entry.modified)];
    for (i, file) in files.files.iter().enumerate() {
        let Some(rel) = crate::list::safe_relative(&file.path) else { continue };
        let Ok(inner) = rel.strip_prefix(&top) else { continue };
        if inner.as_os_str().is_empty() {
            continue;
        }
        let path = pasted.join(inner);
        if file.dir {
            std::fs::create_dir_all(&path)?;
            folders.push((path, file.modified));
        } else {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            fetch_file(files, i, &path).with_context(|| file.path.clone())?;
        }
    }
    folders.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, modified) in folders {
        set_modified(&path, modified);
    }
    Ok(())
}

/// The other side's modification time (seconds since 1970) on a file or folder;
/// none when unknown.
fn set_modified(path: &Path, modified: i64) {
    if modified > 0
        && let Ok(f) = std::fs::File::open(path)
    {
        let _ = f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified as u64));
    }
}

/// One file, with its time; a file not received whole is not left behind.
fn fetch_file(files: &RemoteFiles, index: usize, path: &Path) -> Result<()> {
    if let Err(e) = fetch_to_file(files, index as u32, path) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    set_modified(path, files.files[index].modified);
    Ok(())
}

fn c_path(path: &Path) -> Result<CString> {
    CString::new(path.as_os_str().as_bytes()).context("path with a NUL")
}

fn set_mark(path: &Path, value: &str) -> Result<()> {
    let p = c_path(path)?;
    let name = CString::new(MARK).expect("no NUL");
    // SAFETY: valid C strings and a buffer of the given length.
    let r = unsafe { libc::setxattr(p.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0, 0) };
    if r != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("marking {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
fn get_mark(path: &Path) -> Option<String> {
    read_mark(path).ok().flatten()
}

/// The mark of `path`: `None` without one, an error when it cannot be read
/// (the entry is gone, or the system refuses access).
fn read_mark(path: &Path) -> std::io::Result<Option<String>> {
    let p = c_path(path).map_err(std::io::Error::other)?;
    let name = CString::new(MARK).expect("no NUL");
    let mut buf = [0u8; 128];
    // SAFETY: valid C strings and a buffer of the given length; XATTR_NOFOLLOW
    // so a link to a placeholder is not taken for one.
    let n = unsafe {
        libc::getxattr(p.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, libc::XATTR_NOFOLLOW)
    };
    if n < 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOATTR) => Ok(None),
            _ => Err(error),
        };
    }
    Ok((n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned()))
}

fn remove_mark(path: &Path) -> Result<()> {
    let p = c_path(path)?;
    let name = CString::new(MARK).expect("no NUL");
    // SAFETY: valid C strings.
    unsafe { libc::removexattr(p.as_ptr(), name.as_ptr(), libc::XATTR_NOFOLLOW) };
    Ok(())
}

/// A token telling this offer's placeholders from earlier ones.
fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    hasher.write_u32(std::process::id());
    format!("{:016x}", hasher.finish())
}

/// `~/Library/Caches/com.nuvirahub.paste/<pid>`, removing what processes no
/// longer running left there.
fn paste_root() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library/Caches"))
        .unwrap_or_else(std::env::temp_dir)
        .join("com.nuvirahub.paste");
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let alive = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()).is_some_and(|pid| {
                // SAFETY: signal 0 only checks that the process exists.
                unsafe { libc::kill(pid, 0) == 0 || *libc::__error() == libc::EPERM }
            });
            if !alive {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    base.join(std::process::id().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_round_trip() {
        let dir = std::env::temp_dir().join(format!("nuvira-mark-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a");
        std::fs::File::create(&file).unwrap();
        set_mark(&file, "t/3").unwrap();
        assert_eq!(get_mark(&file).as_deref(), Some("t/3"));
        remove_mark(&file).unwrap();
        assert_eq!(get_mark(&file), None);
        assert!(read_mark(&dir.join("gone")).is_err_and(|e| !denied(&e)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn folders_and_files_take_the_other_sides_time() {
        let dir = std::env::temp_dir().join(format!("nuvira-times-{}", std::process::id()));
        let sub = dir.join("sub dir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.txt"), b"x").unwrap();
        let when = 1_700_000_000;
        let secs = |p: &Path| {
            let t = std::fs::metadata(p).unwrap().modified().unwrap();
            t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
        };
        for path in [sub.join("a.txt"), sub.clone(), dir.clone()] {
            set_modified(&path, when);
            assert_eq!(secs(&path), when, "{}", path.display());
        }
        // Unknown time: left as it is.
        set_modified(&dir, 0);
        assert_eq!(secs(&dir), when);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finder_keep_both_names_are_recognised() {
        assert!(pasted_name_of("photos", "photos", true));
        assert!(pasted_name_of("photos 2", "photos", true));
        assert!(pasted_name_of("photos.d 12", "photos.d", true));
        assert!(pasted_name_of("a b.txt", "a b.txt", false));
        assert!(pasted_name_of("a b 2.txt", "a b.txt", false));
        assert!(pasted_name_of(".profile 2", ".profile", false));
        assert!(!pasted_name_of("photos2", "photos", true));
        assert!(!pasted_name_of("photos copy", "photos", true));
        assert!(!pasted_name_of("photos 2", "photo", true));
        assert!(!pasted_name_of("a b.txt 2", "a b.txt", false));
        assert!(pasted_name_of("a b.txt 2", "a b.txt", true));
    }

    #[test]
    fn names_compare_in_form_c() {
        assert_eq!(nfc("plain.txt"), "plain.txt");
        assert_eq!(nfc("nota e\u{301}.txt"), "nota \u{e9}.txt");
        assert_eq!(nfc("nota \u{e9}.txt"), "nota \u{e9}.txt");
        let offer = Offer {
            token: "t".into(),
            files: RemoteFiles::none(),
            dir: PathBuf::from("/x"),
            top: vec![(nfc("nota \u{e9}.txt"), false, 0), (nfc("cartella A"), true, 3)],
        };
        assert_eq!(offer.entry_named("nota e\u{301}.txt"), Some(0));
        assert_eq!(offer.entry_named("nota e\u{301} 2.txt"), Some(0));
        assert_eq!(offer.entry_named("cartella A 2"), Some(3));
        assert_eq!(offer.entry_named("recents.db"), None);
        assert_eq!(offer.entry_named("nota.txt"), None);
    }

    #[test]
    fn other_apps_containers_are_left_alone() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(in_app_container(&home.join("Library/Containers/com.apple.corerecents.recentsd/Data/x")));
        assert!(in_app_container(&home.join("Library/Group Containers/group.com.apple.notes/x")));
        assert!(!in_app_container(&home.join("Documents/x")));
        assert!(!in_app_container(&home.join("Library/ContainersX/x")));
    }

    #[test]
    fn refused_folders_name_the_protected_ones() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(refused_reason(&home.join("Desktop/x")), "@agent.paste_refused_desktop");
        assert_eq!(refused_reason(&home.join("Documents/a/x")), "@agent.paste_refused_documents");
        assert_eq!(refused_reason(&home.join("Downloads/x")), "@agent.paste_refused_downloads");
        assert_eq!(refused_reason(Path::new("/Volumes/USB/x")), "@agent.paste_refused");
    }
}
