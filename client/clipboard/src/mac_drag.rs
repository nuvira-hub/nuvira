//! macOS: the files dragged at the pointer (A15 b, the agent's side).
//!
//! A drag in Finder (or any Cocoa app) writes what it drags on the drag
//! pasteboard (`NSPasteboard(name: .drag)`), a named pasteboard of the person's
//! session that every process of that session can read while the drag goes on.
//! Barrier and Synergy read it the same way when the pointer leaves a Mac with
//! the button held (`OSXPasteboardPeeker.m`, `getDraggedFileURL`), then fake Esc
//! so that the drag there ends (`OSXScreen::getDraggingFilename`). Nothing is put
//! under the pointer, unlike Windows and X11: the pasteboard is there to read.
//!
//! Its limits, and what is done about them:
//! - the pasteboard keeps the last drag's items after the drag is over: read
//!   later it names files that are no longer dragged. So the probe counts only a
//!   drag that began during the press held now: the pasteboard's `changeCount`
//!   when the agent injected the press ([`pressed`]) must have changed since
//!   (a new drag writes the pasteboard, which moves the count, as WebKit and
//!   Chromium compare it), and the left button must still be down;
//! - the drag is written once it has started, a few pixels after the press: the
//!   probe waits up to [`PROBE_WAIT`] for it, as the Windows and X11 probes do;
//! - Finder's items are `public.file-url` strings, often file reference URLs
//!   (`file:///.file/id=...`): each is turned into a path by `NSURL`
//!   (`filePathURL`); the old `NSFilenamesPboardType` list is the fallback;
//! - drags of file promises (Mail attachments, Photos) have no file URLs:
//!   nothing to offer, as Outlook's virtual files on Windows;
//! - macOS 15.4+ asks before an app reads the *general* pasteboard on its own;
//!   other pasteboards (the drag one) are "always allow" (`NSPasteboard.AccessBehavior`).
//!
//! The agent runs in the person's desktop session on macOS (a LaunchAgent, also
//! the managed one, `LimitLoadToSessionType` Aqua), so it reads their drag
//! pasteboard itself: no helper as SYSTEM needs on Windows. The sign-in
//! screen's agent (root, LoginWindow) has no Finder: it does not offer it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
// The old list type: deprecated, still the fallback (module doc).
#[allow(deprecated)]
use objc2_app_kit::NSFilenamesPboardType;
use objc2_app_kit::{NSPasteboard, NSPasteboardNameDrag, NSPasteboardTypeFileURL};
use objc2_foundation::{NSArray, NSString, NSURL};
use tracing::{debug, info};

/// How long the probe waits for the drag in progress to be written.
pub const PROBE_WAIT: Duration = Duration::from_millis(700);
/// [`pressed`] not called yet.
const NO_PRESS: isize = isize::MIN;
/// The drag pasteboard's count at the last press of the left button injected.
static AT_PRESS: AtomicIsize = AtomicIsize::new(NO_PRESS);

/// `kVK_Escape`.
const ESCAPE: u16 = 0x35;
/// `kCGHIDEventTap`, as the agent's own input.
const HID_TAP: u32 = 0;
/// `kCGEventSourceUserData`, and the value privacy mode lets through
/// (`nuvira_input`'s `privacy_mac::INJECTED_TAG`, "NUVR"): this Esc is the
/// agent's, as its other input.
const USER_DATA: u32 = 42;
const INJECTED_TAG: i64 = 0x4e55_5652;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateKeyboardEvent(
        source: *const std::ffi::c_void,
        key: u16,
        down: bool,
    ) -> *mut std::ffi::c_void;
    fn CGEventSetFlags(event: *mut std::ffi::c_void, flags: u64);
    fn CGEventSetIntegerValueField(event: *mut std::ffi::c_void, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: *mut std::ffi::c_void);
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(object: *const std::ffi::c_void);
}

/// Whether this agent can find dragged files: a person's session (not the
/// sign-in screen's agent, running as root).
pub fn available() -> bool {
    // SAFETY: a plain query.
    unsafe { libc::geteuid() != 0 }
}

/// The left button is about to be pressed by the agent (the viewer's press):
/// what the drag pasteboard holds now is not dragged by this press.
pub fn pressed() {
    AT_PRESS.store(change_count(), Ordering::Release);
}

/// The files dragged at the pointer right now (none: nothing dragged during
/// this press, or not files). When there are some, the drag here is cancelled
/// (Esc), since the viewer takes it over. Blocks for at most [`PROBE_WAIT`].
pub fn probe() -> Result<crate::drag::Probed> {
    let start = Instant::now();
    let at_press = AT_PRESS.load(Ordering::Acquire);
    let mut count = change_count();
    while !began_during_press(at_press, count, left_down()) && start.elapsed() < PROBE_WAIT {
        std::thread::sleep(Duration::from_millis(20));
        count = change_count();
    }
    let held = left_down();
    if !began_during_press(at_press, count, held) {
        info!(
            ms = start.elapsed().as_millis() as u64,
            held,
            known = at_press != NO_PRESS,
            "drag probe done: no drag"
        );
        return Ok(crate::drag::Probed::default());
    }
    let files = dragged_files();
    // Written again meanwhile (another drag): the list may mix both; the next press asks again.
    let after = change_count();
    info!(
        ms = start.elapsed().as_millis() as u64,
        files = files.len(),
        same = after == count,
        "drag probe done"
    );
    if after != count {
        return Ok(crate::drag::Probed::default());
    }
    if !files.is_empty() {
        // The drag goes on in the viewer: cancelled here, nothing is dropped.
        press_escape();
        info!(files = files.len(), "files dragged on this desktop: the drag goes to the viewer");
    } else {
        debug!("a drag, but not of files");
    }
    // The button stays held here: the viewer's release ends it after the Esc.
    Ok(crate::drag::Probed { files, released: false })
}

/// Whether the drag pasteboard (count `now`) holds a drag begun during the
/// press held now (`held`), its count at the press being `at_press`.
fn began_during_press(at_press: isize, now: isize, held: bool) -> bool {
    held && at_press != NO_PRESS && now != at_press
}

/// `None` where there is no pasteboard server: at the sign-in screen AppKit returns
/// NULL, although its header promises an object (the binding's own call panics, and
/// a click there ended the session).
fn drag_pasteboard() -> Option<objc2::rc::Retained<NSPasteboard>> {
    // SAFETY: +[NSPasteboard pasteboardWithName:] with an AppKit constant.
    unsafe { objc2::msg_send![objc2::class!(NSPasteboard), pasteboardWithName: NSPasteboardNameDrag] }
}

/// The drag pasteboard's count; [`NO_PRESS`] (never a drag) without a pasteboard.
fn change_count() -> isize {
    objc2::rc::autoreleasepool(|_| drag_pasteboard().map_or(NO_PRESS, |p| p.changeCount()))
}

/// The left button is down, injected or real (`kCGEventSourceStateCombinedSessionState`,
/// `kCGMouseButtonLeft`; callable from any thread, unlike AppKit's state).
fn left_down() -> bool {
    // SAFETY: a plain query.
    unsafe { CGEventSourceButtonState(0, 0) }
}

/// The files on the drag pasteboard: one `public.file-url` per item (Finder),
/// else the old list of paths.
fn dragged_files() -> Vec<PathBuf> {
    objc2::rc::autoreleasepool(|_| {
        let mut files = Vec::new();
        let Some(pasteboard) = drag_pasteboard() else { return files };
        if let Some(items) = pasteboard.pasteboardItems() {
            for item in items.iter() {
                // SAFETY: an AppKit constant.
                let Some(url) = item.stringForType(unsafe { NSPasteboardTypeFileURL }) else { continue };
                if let Some(path) = file_path(&url) {
                    files.push(path);
                }
            }
        }
        if files.is_empty() {
            #[allow(deprecated)]
            // SAFETY: an AppKit constant; the list is an array of strings when there.
            let list = pasteboard.propertyListForType(unsafe { NSFilenamesPboardType });
            if let Some(list) = list.and_then(|l| l.downcast::<NSArray>().ok()) {
                for path in list.iter() {
                    if let Ok(path) = path.downcast::<NSString>() {
                        files.push(PathBuf::from(path.to_string()));
                    }
                }
            }
        }
        files
    })
}

/// The path of a `file://` URL, file reference URLs (`/.file/id=...`) resolved.
fn file_path(url: &NSString) -> Option<PathBuf> {
    let url = NSURL::URLWithString(url)?;
    if !url.isFileURL() {
        return None;
    }
    let path = url.filePathURL()?.path()?;
    Some(PathBuf::from(path.to_string()))
}

fn press_escape() {
    for down in [true, false] {
        // SAFETY: an event made here, posted and released once.
        unsafe {
            let event = CGEventCreateKeyboardEvent(std::ptr::null(), ESCAPE, down);
            if event.is_null() {
                return;
            }
            CGEventSetFlags(event, 0);
            CGEventSetIntegerValueField(event, USER_DATA, INJECTED_TAG);
            CGEventPost(HID_TAP, event);
            CFRelease(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_drag_begun_during_the_press_counts() {
        // Nothing written since the press: the last drag's items, not this one's.
        assert!(!began_during_press(7, 7, true));
        // Written since the press, button held: dragged now.
        assert!(began_during_press(7, 8, true));
        // Button released meanwhile: over.
        assert!(!began_during_press(7, 8, false));
        // No press injected by this agent: unknown.
        assert!(!began_during_press(NO_PRESS, 8, true));
    }

    #[test]
    fn file_urls_become_paths() {
        let path = |s: &str| file_path(&NSString::from_str(s));
        assert_eq!(
            path("file:///Users/a/My%20Photos/x.jpg"),
            Some(PathBuf::from("/Users/a/My Photos/x.jpg"))
        );
        assert_eq!(path("file:///Users/a/cartella%20%C3%A8/"), Some(PathBuf::from("/Users/a/cartella è")));
        assert_eq!(path("https://example.com/a"), None);
    }
}
