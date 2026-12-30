//! NuviraHub on phones: the Rust core the iOS app and its screen broadcast
//! extension link as a static library, through the C functions below (declared
//! for Swift in `include/nuvira_mobile.h`).
//!
//! The extension encodes the screen with VideoToolbox and hands the frames over
//! ([`nuvira_share_frame`]); this library registers the phone on the server,
//! checks the technician's password and sends the frames, as the desktop agent
//! does. It stays small: the extension may use about 50 MB in all.
//!
//! The app is also a viewer ([`view`]): it connects to a computer by its ID and
//! controls it ([`nuvira_view_start`] and the functions after it), and it reads
//! and changes the address book of a NuviraHub Pro server ([`nuvira_book_request`]).
//!
//! The Android app (`mobile/android`) loads the same core as a shared library and
//! reaches these functions through JNI (`android.rs`).

#![allow(clippy::missing_safety_doc)] // the header says it, for Swift

#[cfg(target_os = "android")]
mod android;
pub mod annexb;
pub mod book;
pub mod events;
pub mod server;
pub mod session;
pub mod share;
pub mod sound;
pub mod transfer;
pub mod view;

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
/// First line of every log. Those up to 0.99.22 have none and held the text sent to the
/// computer's clipboard: they are emptied at the first start.
const LOG_HEADER: &str = "# NuviraHub mobile log 2\n";
/// The logs of the iOS app and of its broadcast extension (Android: the first only):
/// whichever starts first clears the old ones of both.
const LOG_FILES: [&str; 2] = ["app.log", "broadcast.log"];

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

/// Whether the log at `path` was written by a version before [`LOG_HEADER`].
fn old_log(path: &Path) -> bool {
    use std::io::Read;
    let mut start = Vec::new();
    std::fs::File::open(path).is_ok_and(|f| {
        f.take(LOG_HEADER.len() as u64).read_to_end(&mut start).is_err() || start != LOG_HEADER.as_bytes()
    })
}

/// Removes the log at `path`, or empties it when it cannot be removed.
fn drop_log(path: &Path) {
    if std::fs::remove_file(path).is_err() {
        let _ = std::fs::OpenOptions::new().write(true).truncate(true).open(path);
    }
}

/// The log at `path` opened for writing, without what older versions left in it and
/// in the ones next to it.
fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    use std::io::Write;
    let mut logs: Vec<_> = LOG_FILES.iter().map(|name| path.with_file_name(name)).collect();
    logs.push(path.to_path_buf());
    for log in logs {
        if old_log(&log) {
            drop_log(&log);
        }
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        drop_log(path);
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    if file.metadata()?.len() == 0 {
        file.write_all(LOG_HEADER.as_bytes())?;
    }
    Ok(file)
}

fn start_log(path: &Path) {
    let Ok(file) = open_log(path) else { return };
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
        let signal = tokio::time::timeout(
            Duration::from_secs(40),
            share::register(&server, &identity, &name, false, Default::default()),
        )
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
                unsafe { *error = owned(server::reason(&e, server::FAILED)) };
            }
            std::ptr::null_mut()
        }
    }
}

/// Whether `server` is written as a server address (empty: the public server):
/// a host name, an IPv4 or IPv6 address, an optional port. Says nothing about
/// whether it exists: [`nuvira_mobile_check_server`] does.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_mobile_server_valid(server: *const c_char) -> bool {
    // SAFETY: string from the caller.
    server::valid_address(&unsafe { text(server) })
}

/// Whether `server` (empty: the public server) answers, without registering
/// anything on it. Blocks up to about 7 s: call it off the main thread. NULL when
/// it answers, otherwise the reason (a message key, "@net.dns"...); free it with
/// [`nuvira_string_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_mobile_check_server(server: *const c_char) -> *mut c_char {
    // SAFETY: string from the caller.
    let server = unsafe { text(server) };
    match runtime().block_on(server::probe(&server)) {
        Ok(()) => std::ptr::null_mut(),
        Err(reason) => owned(reason),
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

/// A request to the address book of a NuviraHub Pro server, as JSON ([`book::Request`]).
/// Blocks until the server answers (at most about 60 s): call it off the main
/// thread, one at a time. Returns the answer as JSON, or NULL with `*error` set
/// (a message key starting with '@', or a text); free both with
/// [`nuvira_string_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_book_request(request: *const c_char, error: *mut *mut c_char) -> *mut c_char {
    // SAFETY: string from the caller.
    let request = unsafe { text(request) };
    let result = runtime().block_on(async move {
        tokio::time::timeout(Duration::from_secs(60), book::handle(&request))
            .await
            .map_err(|_| anyhow::anyhow!("@mobile.server_no_answer"))?
    });
    match result {
        Ok(answer) => owned(answer),
        Err(e) => {
            let text = server::reason(&e, server::SERVER_ERROR);
            tracing::debug!("address book request: {e:#} ({text})");
            if !error.is_null() {
                // SAFETY: the caller gave a pointer to write to.
                unsafe { *error = owned(text) };
            }
            std::ptr::null_mut()
        }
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
    let share = Share::new(Sink::new(callback, context), password, name, false);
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

/// A session of the viewer in progress (opaque to Swift).
pub struct NuviraView {
    view: Arc<view::View>,
    task: tokio::task::JoinHandle<()>,
}

/// Connects to the computer `target` (an ID) through `server` (empty: the public
/// server) with `password`. Events arrive as JSON on `callback`, frames on
/// `frames` (both with `context`, from any thread) until [`nuvira_view_stop`]
/// returns; the last event is always "ended". NULL when `target` is empty.
/// `account_token`: the address book sign-in (NuviraHub Pro: the server's rules
/// and session log name the account), empty or NULL without one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_start(
    server: *const c_char,
    device_name: *const c_char,
    target: *const c_char,
    password: *const c_char,
    account_token: *const c_char,
    callback: Option<extern "C" fn(*mut c_void, *const c_char)>,
    frames: Option<view::FrameCallback>,
    context: *mut c_void,
) -> *mut NuviraView {
    // SAFETY: strings from the caller.
    let request = unsafe {
        view::Request {
            server: text(server),
            device_name: text(device_name),
            target: text(target).chars().filter(|c| !c.is_whitespace()).collect(),
            password: text(password),
            account_token: text(account_token),
        }
    };
    if request.target.is_empty() {
        return std::ptr::null_mut();
    }
    let (view, channels) = view::View::new(Sink::new(callback, context));
    let frames = view::FrameSink::new(frames, context);
    let task = runtime().spawn(view::run(view.clone(), request, channels, frames));
    Box::into_raw(Box::new(NuviraView { view, task }))
}

/// Runs `f` with the view, when there is one.
unsafe fn with_view(view: *const NuviraView, f: impl FnOnce(&view::View)) {
    // SAFETY: a view from nuvira_view_start, not stopped yet (header).
    if let Some(v) = unsafe { view.as_ref() } {
        f(&v.view);
    }
}

/// The pointer at `x`, `y` (0 to 1 across the picture).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_mouse_move(view: *const NuviraView, x: f32, y: f32) {
    use nuvira_proto::v1::{MouseMove, input_event::Event};
    let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
    unsafe { with_view(view, |v| v.input(Event::MouseMove(MouseMove { x, y }))) };
}

/// A mouse button (1 left, 2 right, 3 middle) pressed or released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_mouse_button(view: *const NuviraView, button: i32, down: bool) {
    use nuvira_proto::v1::{MouseButton, input_event::Event};
    unsafe { with_view(view, |v| v.input(Event::MouseButton(MouseButton { button, down }))) };
}

/// The wheel, in units of 120 per notch (positive `dy`: away from the person,
/// up; positive `dx`: right).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_wheel(view: *const NuviraView, dx: i32, dy: i32) {
    use nuvira_proto::v1::{MouseWheel, input_event::Event};
    unsafe { with_view(view, |v| v.input(Event::MouseWheel(MouseWheel { dx, dy }))) };
}

/// A key by its W3C code ("KeyA", "Enter", "ControlLeft"...) pressed or released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_key(view: *const NuviraView, code: *const c_char, down: bool) {
    use nuvira_proto::v1::{Key, input_event::Event};
    let code = unsafe { text(code) };
    if !code.is_empty() {
        unsafe { with_view(view, |v| v.input(Event::Key(Key { code, down }))) };
    }
}

/// Characters typed as they are (the phone's keyboard), for computers that take
/// text ("connected" event's `text`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_text(view: *const NuviraView, typed: *const c_char) {
    use nuvira_proto::v1::{Text, input_event::Event};
    let typed = unsafe { text(typed) };
    if !typed.is_empty() {
        unsafe { with_view(view, |v| v.input(Event::Text(Text { text: typed }))) };
    }
}

/// Ctrl+Alt+Del on the computer (Windows).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_secure_attention(view: *const NuviraView) {
    use nuvira_proto::v1::{SecureAttention, input_event::Event};
    unsafe { with_view(view, |v| v.input(Event::SecureAttention(SecureAttention {}))) };
}

/// A chat message to the person at the computer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_chat(view: *const NuviraView, message: *const c_char) {
    use nuvira_proto::v1::{Chat, control_message::Msg};
    let message = unsafe { text(message) };
    if !message.trim().is_empty() {
        unsafe { with_view(view, |v| v.control(Msg::Chat(Chat { text: message }))) };
    }
}

/// Shows another screen of the computer ("displays" event's `index`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_select_display(view: *const NuviraView, index: u32) {
    use nuvira_proto::v1::{SelectDisplay, control_message::Msg};
    unsafe { with_view(view, |v| v.control(Msg::SelectDisplay(SelectDisplay { index }))) };
}

/// Asks the computer for a keyframe (the decoder lost track).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_request_keyframe(view: *const NuviraView) {
    use nuvira_proto::v1::{RequestKeyframe, control_message::Msg};
    unsafe { with_view(view, |v| v.control(Msg::RequestKeyframe(RequestKeyframe {}))) };
}

/// The two-factor code after a "code_required" event; empty or NULL: given up.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_code(view: *const NuviraView, code: *const c_char) {
    let code = unsafe { text(code) };
    unsafe { with_view(view, |v| v.give_code(code.trim().to_string())) };
}

/// A command of the session menu as JSON (`view::Command`: {"cmd":"clipboard",
/// "text":"...","paste":true}, {"cmd":"quality","quality":"sharp"}, ...). Its
/// answers come as events.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_command(view: *const NuviraView, json: *const c_char) {
    let json = unsafe { text(json) };
    unsafe { with_view(view, |v| v.command(&json)) };
}

/// Where the computer's sound goes: `callback` gets 48 kHz interleaved stereo
/// 16-bit samples (the buffer lives during the call), from any thread, with
/// `context`, until [`nuvira_view_stop`] returns; NULL: not played.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_set_audio(
    view: *const NuviraView,
    callback: Option<sound::AudioCallback>,
    context: *mut c_void,
) {
    let sink = callback.map(|c| sound::AudioSink::new(c, context));
    unsafe { with_view(view, |v| v.set_audio(sink)) };
}

/// Ends the session (if still open) and frees `view`. When it returns, no
/// callback runs any more.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nuvira_view_stop(view: *mut NuviraView) {
    if view.is_null() {
        return;
    }
    // SAFETY: made by Box::into_raw in nuvira_view_start, stopped once.
    let NuviraView { view, mut task } = *unsafe { Box::from_raw(view) };
    view.stop.send_replace(true);
    view.give_code(String::new());
    // The computer gets the close; at most a few seconds, then the task is cut
    // short (and waited for: no callback after this returns).
    runtime().block_on(async {
        if tokio::time::timeout(Duration::from_secs(4), &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
        // Files still going have tasks of their own.
        view.end_transfers().await;
    });
    view.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the app frees after nuvira_view_stop: the events seen, and whether one came after.
    #[derive(Default)]
    struct Bridge {
        events: std::sync::Mutex<Vec<String>>,
        freed: std::sync::atomic::AtomicBool,
        late: std::sync::atomic::AtomicBool,
    }

    extern "C" fn note(context: *mut c_void, json: *const c_char) {
        use std::sync::atomic::Ordering;
        // SAFETY: the test's bridge outlives every event; a JSON string.
        let (bridge, json) = unsafe { (&*(context as *const Bridge), CStr::from_ptr(json)) };
        if bridge.freed.load(Ordering::SeqCst) {
            bridge.late.store(true, Ordering::SeqCst);
        }
        // An app that takes its time: the stop must wait for it.
        std::thread::sleep(Duration::from_millis(20));
        bridge.events.lock().unwrap().push(json.to_str().unwrap().into());
    }

    #[test]
    fn no_event_of_a_transfer_after_the_stop() {
        use std::sync::atomic::Ordering;
        let bridge = Bridge::default();
        let (view, _channels) = view::View::new(Sink::new(Some(note), &raw const bridge as *mut c_void));
        // Transfers that never end and tell their progress all the time.
        let runtime = runtime();
        let guard = runtime.enter();
        for id in 0..3 {
            let v = view.clone();
            view.spawn_transfer(async move {
                loop {
                    v.emit(view::ViewEvent::Transfer { id, done: 1, total: 2 });
                    tokio::time::sleep(Duration::from_millis(u64::from(id))).await;
                }
            });
        }
        // A session already over (the network lost): only the transfers are left.
        let task = runtime.spawn(async {});
        drop(guard);
        while bridge.events.lock().unwrap().len() < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let kept = view.clone();
        // SAFETY: a view made as nuvira_view_start does, stopped once.
        unsafe { nuvira_view_stop(Box::into_raw(Box::new(NuviraView { view, task }))) };
        bridge.freed.store(true, Ordering::SeqCst);
        let seen = bridge.events.lock().unwrap().len();
        // Whoever still holds the view tells nobody.
        kept.emit(view::ViewEvent::Reconnecting);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!bridge.late.load(Ordering::SeqCst));
        assert_eq!(bridge.events.lock().unwrap().len(), seen);
    }

    #[test]
    fn logs_of_older_versions_are_emptied_once() {
        let dir = std::env::temp_dir().join(format!("nuvira-mobile-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (app, broadcast) = (dir.join("app.log"), dir.join("broadcast.log"));
        std::fs::write(&app, "INFO menu command=Clipboard { text: \"hunter2\", paste: true }\n").unwrap();
        std::fs::write(&broadcast, "INFO old\n").unwrap();
        drop(open_log(&app).unwrap());
        assert_eq!(std::fs::read_to_string(&app).unwrap(), LOG_HEADER);
        assert!(!broadcast.exists());
        // From now on kept from one start to the next, also by the other process.
        std::fs::write(&app, format!("{LOG_HEADER}a line\n")).unwrap();
        drop(open_log(&broadcast).unwrap());
        drop(open_log(&app).unwrap());
        assert_eq!(std::fs::read_to_string(&app).unwrap(), format!("{LOG_HEADER}a line\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
                    let name = before.rsplit([' ', '*']).next()?;
                    name.starts_with("nuvira_").then(|| name.to_string())
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(exported, declared);
    }
}
