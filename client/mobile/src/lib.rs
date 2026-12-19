//! NuviraHub on phones: the Rust core the iOS app and its screen broadcast
//! extension link as a static library, through the C functions below (declared
//! for Swift in `include/nuvira_mobile.h`).
//!
//! The extension encodes the screen with VideoToolbox and hands the frames over
//! ([`nuvira_share_frame`]); this library registers the phone on the server,
//! checks the technician's password and sends the frames, as the desktop agent
//! does. It stays small: the extension may use about 50 MB in all.

#![allow(clippy::missing_safety_doc)] // the header says it, for Swift

pub mod annexb;
pub mod events;
pub mod session;
pub mod share;

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use events::Sink;
use share::{Frame, Share};

/// Two worker threads: the network and the frames of one session.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("nuvira")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// The log file is cut back to nothing past this size, at the next start.
const LOG_LIMIT: u64 = 1 << 20;

unsafe fn text(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: the caller passes a NUL-terminated string (header).
    unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned()
}

fn owned(s: String) -> *mut c_char {
    CString::new(s).map_or(std::ptr::null_mut(), CString::into_raw)
}

/// Sets the data folder (the App Group container: the device key and the
/// server's fingerprint, shared by the app and the extension) and the log file.
/// Call once per process, first, before any other thread uses the library.
/// Returns 0, or -1 when the folder cannot be created.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_mobile_init(data_dir: *const c_char, log_file: *const c_char) -> i32 {
    // SAFETY: strings from the caller.
    let (dir, log) = unsafe { (text(data_dir), text(log_file)) };
    if !dir.is_empty() {
        if std::fs::create_dir_all(&dir).is_err() {
            return -1;
        }
        // SAFETY: called first, before the library starts any thread (header).
        unsafe { std::env::set_var("NUVIRA_DATA_DIR", &dir) };
    }
    if !log.is_empty() {
        start_log(Path::new(&log));
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "NuviraHub mobile core started");
    0
}

fn start_log(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let _ = std::fs::remove_file(path);
    }
    let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) else { return };
    let filter = tracing_subscriber::EnvFilter::try_from_env("NUVIRA_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file))
        .try_init();
}

/// A new temporary password, easy to dictate (8 characters). Free it with
/// [`nuvira_string_free`].
#[unsafe(no_mangle)]
pub extern "C" fn nuvira_mobile_random_password() -> *mut c_char {
    owned(nuvira_secret::random_password())
}

/// The ID this phone had at its last registration, or NULL. Free it with
/// [`nuvira_string_free`].
#[unsafe(no_mangle)]
pub extern "C" fn nuvira_mobile_cached_id() -> *mut c_char {
    let path = nuvira_transport::identity::data_dir().join(share::ID_FILE);
    match std::fs::read_to_string(path) {
        Ok(id) if !id.trim().is_empty() => owned(id.trim().to_string()),
        _ => std::ptr::null_mut(),
    }
}

/// Registers the phone on `server` (empty: the public server) without taking
/// connections, to learn its ID. Blocks up to about 40 s: call it off the main
/// thread. Returns the ID, or NULL with `*error` set (when `error` is not NULL);
/// free both with [`nuvira_string_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_mobile_register(
    server: *const c_char,
    device_name: *const c_char,
    error: *mut *mut c_char,
) -> *mut c_char {
    // SAFETY: strings from the caller.
    let (server, name) = unsafe { (text(server), text(device_name)) };
    let result = runtime().block_on(async move {
        let server = nuvira_transport::signal::server_or_public(&server).to_string();
        let path = nuvira_transport::identity::data_dir().join(share::KEY_FILE);
        let identity =
            tokio::task::spawn_blocking(move || nuvira_transport::identity::Identity::load_or_create(&path))
                .await??;
        let signal =
            tokio::time::timeout(Duration::from_secs(40), share::register(&server, &identity, &name, false))
                .await
                .map_err(|_| anyhow::anyhow!("no answer from the server"))??;
        signal.conn.close(0u32.into(), b"bye");
        anyhow::Ok(signal.device_id)
    });
    match result {
        Ok(id) => owned(id),
        Err(e) => {
            tracing::warn!("registration: {e:#}");
            if !error.is_null() {
                // SAFETY: the caller gave a pointer to write to.
                unsafe { *error = owned(format!("{e:#}")) };
            }
            std::ptr::null_mut()
        }
    }
}

/// Frees a string this library returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_string_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: made by CString::into_raw here.
        drop(unsafe { CString::from_raw(s) });
    }
}

/// A screen share in progress (opaque to Swift).
pub struct NuviraShare {
    share: Arc<Share>,
    task: tokio::task::JoinHandle<()>,
}

/// Starts sharing: registers on `server` (empty: the public server) and lets in
/// one technician with `password`. Events arrive as JSON on `callback` (with
/// `context`), from any thread, until [`nuvira_share_stop`] returns; the callback
/// must not call back into this library on the same thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_share_start(
    server: *const c_char,
    device_name: *const c_char,
    password: *const c_char,
    callback: Option<extern "C" fn(*mut c_void, *const c_char)>,
    context: *mut c_void,
) -> *mut NuviraShare {
    // SAFETY: strings from the caller.
    let (server, name, password) = unsafe { (text(server), text(device_name), text(password)) };
    if password.is_empty() {
        return std::ptr::null_mut();
    }
    let share = Share::new(Sink::new(callback, context), password, name);
    let task = runtime().spawn(share::run(share.clone(), server));
    Box::into_raw(Box::new(NuviraShare { share, task }))
}

/// Whether a technician is watching (frames are wanted): the extension can skip
/// encoding meanwhile.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_share_wants_frames(share: *const NuviraShare) -> bool {
    // SAFETY: a share from nuvira_share_start, not stopped yet.
    unsafe { share.as_ref() }.is_some_and(|s| s.share.wants_frames())
}

/// One encoded frame from VideoToolbox: `avcc` (NAL units after big-endian
/// lengths of `length_size` bytes) and, for keyframes, the SPS and PPS (without
/// start codes; NULL and 0 otherwise). `capture_us`: the capture time in
/// microseconds since 1970; `encode_us`: how long encoding took.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_share_frame(
    share: *const NuviraShare,
    avcc: *const u8,
    avcc_len: usize,
    length_size: u32,
    sps: *const u8,
    sps_len: usize,
    pps: *const u8,
    pps_len: usize,
    keyframe: bool,
    width: u32,
    height: u32,
    capture_us: u64,
    encode_us: u32,
) {
    // SAFETY: a share from nuvira_share_start, not stopped yet.
    let Some(share) = (unsafe { share.as_ref() }) else { return };
    if avcc.is_null() || !share.share.wants_frames() {
        return;
    }
    let slice = |p: *const u8, n: usize| -> &[u8] {
        if p.is_null() || n == 0 {
            &[]
        } else {
            // SAFETY: the caller passes valid buffers of these lengths for the call.
            unsafe { std::slice::from_raw_parts(p, n) }
        }
    };
    let (avcc, sps, pps) = (slice(avcc, avcc_len), slice(sps, sps_len), slice(pps, pps_len));
    let sets: Vec<&[u8]> = [sps, pps].into_iter().filter(|s| !s.is_empty()).collect();
    let Some(data) = annexb::from_avcc(avcc, length_size as usize, &sets) else {
        tracing::warn!("frame not in AVCC: dropped");
        share.share.ask_keyframe();
        return;
    };
    share.share.push(Frame { data, keyframe, width, height, capture_us, encode_us });
}

/// A chat message to the technician watching.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_share_chat(share: *const NuviraShare, message: *const c_char) {
    // SAFETY: as above.
    if let Some(share) = unsafe { share.as_ref() } {
        share.share.send_chat(unsafe { text(message) });
    }
}

/// Ends the session in progress (the person at the phone); sharing goes on.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_share_end_session(share: *const NuviraShare) {
    // SAFETY: as above.
    if let Some(share) = unsafe { share.as_ref() } {
        share.share.end_session();
    }
}

/// Stops sharing (the session in progress ends) and frees `share`. When it
/// returns, no callback runs any more.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_share_stop(share: *mut NuviraShare) {
    if share.is_null() {
        return;
    }
    // SAFETY: made by Box::into_raw in nuvira_share_start, stopped once.
    let NuviraShare { share, task } = *unsafe { Box::from_raw(share) };
    share.stop.send_replace(true);
    // The viewer gets the close with its reason; at most a few seconds.
    let _ = runtime().block_on(async { tokio::time::timeout(Duration::from_secs(4), task).await });
    share.close();
}

#[cfg(test)]
mod tests {
    /// Every C function is declared for Swift in the header, and only those.
    #[test]
    fn the_header_declares_every_function() {
        let source = include_str!("lib.rs");
        let header = include_str!("../include/nuvira_mobile.h");
        let names = |text: &str, marker: &str| -> Vec<String> {
            let mut v: Vec<String> = text
                .match_indices(marker)
                .map(|(at, _)| {
                    let rest = &text[at + marker.len()..];
                    rest[..rest.find('(').unwrap()].trim().to_string()
                })
                .filter(|n| n.starts_with("nuvira_"))
                .collect();
            v.sort();
            v.dedup();
            v
        };
        let exported = names(source, "extern \"C\" fn ");
        let declared: Vec<String> = {
            let mut v: Vec<String> = header
                .lines()
                .filter(|l| !l.trim_start().starts_with("//") && !l.contains("typedef"))
                .filter_map(|l| {
                    let before = &l[..l.find('(')?];
                    let name = before.rsplit(|c: char| c == ' ' || c == '*').next()?;
                    name.starts_with("nuvira_").then(|| name.to_string())
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(exported, declared);
    }
}
