//! Android: the same core for the Kotlin app (`mobile/android`, class
//! `dev.nuvirahub.app.Native`) through JNI. The viewer's functions wrap the C
//! functions of `lib.rs`; its callbacks reach a Kotlin listener (`ViewListener`:
//! `onEvent(json)`, `onFrame(annexB, sps, pps, keyframe)`). The share (this phone
//! seen and controlled, `share*`) uses the core directly: MediaCodec gives Annex B
//! already, and the control of the phone is Android's only; its events reach a
//! `ShareListener` (`onEvent(json)`).
//!
//! Frames go to Kotlin in Annex B (start codes), as MediaCodec takes them; SPS and
//! PPS apart too, without start codes, when the frame brings them (the decoder is
//! made, or made again, with them).

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Arc, Mutex};

use jni::objects::JByteArray;
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jboolean, jfloat, jint, jlong, jstring};
use jni::{JNIEnv, JavaVM};

use crate::events::Sink;
use crate::share::{Frame, Share};
use crate::{NuviraView, annexb, runtime};

/// `bytes` as a Java byte[], or null.
fn array<'a>(env: &mut JNIEnv<'a>, bytes: Option<&[u8]>) -> jni::errors::Result<JObject<'a>> {
    Ok(match bytes {
        Some(b) => JObject::from(env.byte_array_from_slice(b)?),
        None => JObject::null(),
    })
}

/// What the viewer's callbacks need: the listener and how to call it.
struct Bridge {
    vm: JavaVM,
    listener: GlobalRef,
    on_event: jni::objects::JMethodID,
    /// The viewer's only.
    on_frame: Option<jni::objects::JMethodID>,
    /// The viewer's only: the computer's sound (`onAudio(short[])`).
    on_audio: Option<jni::objects::JMethodID>,
}

impl Bridge {
    fn new(env: &mut JNIEnv, listener: &JObject, frames: bool) -> jni::errors::Result<Bridge> {
        let class = env.get_object_class(listener)?;
        let on_frame = if frames { Some(env.get_method_id(&class, "onFrame", "([B[B[BZ)V")?) } else { None };
        let on_audio = if frames { Some(env.get_method_id(&class, "onAudio", "([S)V")?) } else { None };
        Ok(Bridge {
            vm: env.get_java_vm()?,
            on_event: env.get_method_id(&class, "onEvent", "(Ljava/lang/String;)V")?,
            on_frame,
            on_audio,
            listener: env.new_global_ref(listener)?,
        })
    }
}

/// A session as Kotlin holds it (a `long`).
struct AndroidView {
    view: *mut NuviraView,
    bridge: *mut Bridge,
}

fn string(env: &mut JNIEnv, s: &JString) -> CString {
    let text: String =
        if s.is_null() { String::new() } else { env.get_string(s).map(Into::into).unwrap_or_default() };
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// A string the core returned, freed.
fn take(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: a string of the core, NUL-terminated, freed right after.
    let text = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    // SAFETY: as above.
    unsafe { crate::nuvira_string_free(ptr) };
    Some(text)
}

fn java_string(env: &mut JNIEnv, text: &str) -> jstring {
    env.new_string(text).map(JString::into_raw).unwrap_or(std::ptr::null_mut())
}

/// Clears an exception the listener threw (it must not reach the core's threads).
fn clear(env: &mut JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

extern "C" fn event(context: *mut c_void, json: *const c_char) {
    // SAFETY: the bridge lives until nuvira_view_stop returned (viewStop).
    let bridge = unsafe { &*(context as *const Bridge) };
    // SAFETY: a JSON string of the core.
    let json = unsafe { CStr::from_ptr(json) }.to_string_lossy();
    let Ok(mut env) = bridge.vm.attach_current_thread_permanently() else { return };
    let _ = env.with_local_frame(4, |env| -> jni::errors::Result<()> {
        let text = env.new_string(&*json)?;
        // SAFETY: onEvent(String) -> void, looked up on the listener's class.
        unsafe {
            env.call_method_unchecked(
                &bridge.listener,
                bridge.on_event,
                ReturnType::Primitive(Primitive::Void),
                &[JValue::Object(&text).as_jni()],
            )
        }?;
        Ok(())
    });
    clear(&mut env);
}

#[allow(clippy::too_many_arguments)] // the C callback's shape
extern "C" fn frame(
    context: *mut c_void,
    data: *const u8,
    len: usize,
    sps: *const u8,
    sps_len: usize,
    pps: *const u8,
    pps_len: usize,
    keyframe: bool,
) {
    // SAFETY: as in `event`.
    let bridge = unsafe { &*(context as *const Bridge) };
    let Some(on_frame) = bridge.on_frame else { return };
    let slice = |ptr: *const u8, len: usize| {
        // SAFETY: buffers of the core, alive during the call.
        if ptr.is_null() || len == 0 { None } else { Some(unsafe { std::slice::from_raw_parts(ptr, len) }) }
    };
    let Some(avcc) = slice(data, len) else { return };
    let Some(annex_b) = annexb::from_avcc(avcc, 4, &[]) else { return };
    let (sps, pps) = (slice(sps, sps_len), slice(pps, pps_len));
    let Ok(mut env) = bridge.vm.attach_current_thread_permanently() else { return };
    let _ = env.with_local_frame(8, |env| -> jni::errors::Result<()> {
        let data = env.byte_array_from_slice(&annex_b)?;
        let (sps, pps) = (array(env, sps)?, array(env, pps)?);
        // SAFETY: onFrame(byte[], byte[], byte[], boolean) -> void.
        unsafe {
            env.call_method_unchecked(
                &bridge.listener,
                on_frame,
                ReturnType::Primitive(Primitive::Void),
                &[
                    JValue::Object(&data).as_jni(),
                    JValue::Object(&sps).as_jni(),
                    JValue::Object(&pps).as_jni(),
                    JValue::Bool(keyframe.into()).as_jni(),
                ],
            )
        }?;
        Ok(())
    });
    clear(&mut env);
}

/// The computer's sound to `onAudio(short[])`: 48 kHz interleaved stereo.
extern "C" fn audio(context: *mut c_void, samples: *const i16, count: usize) {
    // SAFETY: as in `event`.
    let bridge = unsafe { &*(context as *const Bridge) };
    let Some(on_audio) = bridge.on_audio else { return };
    if samples.is_null() || count == 0 {
        return;
    }
    // SAFETY: a buffer of the core, alive during the call.
    let samples = unsafe { std::slice::from_raw_parts(samples, count) };
    let Ok(mut env) = bridge.vm.attach_current_thread_permanently() else { return };
    let _ = env.with_local_frame(4, |env| -> jni::errors::Result<()> {
        let array = env.new_short_array(samples.len() as i32)?;
        env.set_short_array_region(&array, 0, samples)?;
        // SAFETY: onAudio(short[]) -> void.
        unsafe {
            env.call_method_unchecked(
                &bridge.listener,
                on_audio,
                ReturnType::Primitive(Primitive::Void),
                &[JValue::Object(&array).as_jni()],
            )
        }?;
        Ok(())
    });
    clear(&mut env);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_init(
    mut env: JNIEnv,
    _: JClass,
    data_dir: JString,
    log_file: JString,
) -> jint {
    let (dir, log) = (string(&mut env, &data_dir), string(&mut env, &log_file));
    // SAFETY: strings made above; called once, first (the app's start).
    unsafe { crate::nuvira_mobile_init(dir.as_ptr(), log.as_ptr()) }
}

/// The address book (`nuvira_book_request`): the answer's JSON, or a
/// `dev.nuvirahub.app.NuviraException` with the core's message.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_bookRequest(
    mut env: JNIEnv,
    _: JClass,
    request: JString,
) -> jstring {
    let request = string(&mut env, &request);
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: a string made above, an out pointer of ours.
    let answer = take(unsafe { crate::nuvira_book_request(request.as_ptr(), &mut error) });
    match answer {
        Some(answer) => java_string(&mut env, &answer),
        None => {
            let message = take(error).unwrap_or_else(|| "@err.unexpected".into());
            let _ = env.throw_new("dev/nuvirahub/app/NuviraException", message);
            std::ptr::null_mut()
        }
    }
}

/// Starts a session (`nuvira_view_start`); 0 when it cannot start.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewStart(
    mut env: JNIEnv,
    _: JClass,
    server: JString,
    device_name: JString,
    target: JString,
    password: JString,
    account_token: JString,
    listener: JObject,
) -> jlong {
    let strings = [&server, &device_name, &target, &password, &account_token].map(|s| string(&mut env, s));
    let Ok(bridge) = Bridge::new(&mut env, &listener, true) else {
        clear(&mut env);
        return 0;
    };
    let bridge = Box::into_raw(Box::new(bridge));
    let [server, device_name, target, password, token] = &strings;
    // SAFETY: strings made above; the bridge outlives the view (viewStop).
    let view = unsafe {
        crate::nuvira_view_start(
            server.as_ptr(),
            device_name.as_ptr(),
            target.as_ptr(),
            password.as_ptr(),
            token.as_ptr(),
            Some(event),
            Some(frame),
            bridge.cast(),
        )
    };
    if view.is_null() {
        // SAFETY: made above, never handed out.
        drop(unsafe { Box::from_raw(bridge) });
        return 0;
    }
    // SAFETY: the view made above; the bridge outlives it (viewStop).
    unsafe { crate::nuvira_view_set_audio(view, Some(audio), bridge.cast()) };
    Box::into_raw(Box::new(AndroidView { view, bridge })) as jlong
}

fn view(handle: jlong) -> *const NuviraView {
    // SAFETY: a handle of viewStart not stopped yet (the Kotlin side forgets it
    // before viewStop), or 0.
    unsafe { (handle as *const AndroidView).as_ref() }.map_or(std::ptr::null(), |v| v.view)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewMouseMove(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
    x: jfloat,
    y: jfloat,
) {
    // SAFETY: see `view`.
    unsafe { crate::nuvira_view_mouse_move(view(handle), x, y) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewMouseButton(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
    button: jint,
    down: jboolean,
) {
    // SAFETY: see `view`.
    unsafe { crate::nuvira_view_mouse_button(view(handle), button, down != 0) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewWheel(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
    dx: jint,
    dy: jint,
) {
    // SAFETY: see `view`.
    unsafe { crate::nuvira_view_wheel(view(handle), dx, dy) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewKey(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    code: JString,
    down: jboolean,
) {
    let code = string(&mut env, &code);
    // SAFETY: see `view`; a string made above.
    unsafe { crate::nuvira_view_key(view(handle), code.as_ptr(), down != 0) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewText(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    text: JString,
) {
    let text = string(&mut env, &text);
    // SAFETY: see `view`; a string made above.
    unsafe { crate::nuvira_view_text(view(handle), text.as_ptr()) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewSecureAttention(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) {
    // SAFETY: see `view`.
    unsafe { crate::nuvira_view_secure_attention(view(handle)) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewChat(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    message: JString,
) {
    let message = string(&mut env, &message);
    // SAFETY: see `view`; a string made above.
    unsafe { crate::nuvira_view_chat(view(handle), message.as_ptr()) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewSelectDisplay(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
    index: jint,
) {
    // SAFETY: see `view`.
    unsafe { crate::nuvira_view_select_display(view(handle), index as u32) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewRequestKeyframe(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) {
    // SAFETY: see `view`.
    unsafe { crate::nuvira_view_request_keyframe(view(handle)) }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewCode(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    code: JString,
) {
    let code = string(&mut env, &code);
    // SAFETY: see `view`; a string made above.
    unsafe { crate::nuvira_view_code(view(handle), code.as_ptr()) }
}

/// A command of the session menu as JSON (`nuvira_view_command`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewCommand(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    json: JString,
) {
    let json = string(&mut env, &json);
    // SAFETY: see `view`; a string made above.
    unsafe { crate::nuvira_view_command(view(handle), json.as_ptr()) }
}

/// Ends the session and frees it: no callback runs after this returns.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_viewStop(_: JNIEnv, _: JClass, handle: jlong) {
    if handle == 0 {
        return;
    }
    // SAFETY: a handle of viewStart, stopped once (the Kotlin side forgets it).
    let android = unsafe { Box::from_raw(handle as *mut AndroidView) };
    // SAFETY: the view of that handle; after this no callback uses the bridge.
    unsafe { crate::nuvira_view_stop(android.view) };
    // SAFETY: made by viewStart, no longer used.
    drop(unsafe { Box::from_raw(android.bridge) });
}

/// The temporary password to give the technician: 8 characters, easy to dictate.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_randomPassword(mut env: JNIEnv, _: JClass) -> jstring {
    java_string(&mut env, &nuvira_secret::random_password())
}

/// The ID of the last registration (`nuvira_mobile_cached_id`), or null.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_cachedId(mut env: JNIEnv, _: JClass) -> jstring {
    match take(crate::nuvira_mobile_cached_id()) {
        Some(id) => java_string(&mut env, &id),
        None => std::ptr::null_mut(),
    }
}

/// Registers without taking connections, to learn the ID (`nuvira_mobile_register`);
/// blocks up to about 40 s. A `NuviraException` with the core's message when it fails.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_register(
    mut env: JNIEnv,
    _: JClass,
    server: JString,
    device_name: JString,
) -> jstring {
    let (server, name) = (string(&mut env, &server), string(&mut env, &device_name));
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: strings made above, an out pointer of ours.
    match take(unsafe { crate::nuvira_mobile_register(server.as_ptr(), name.as_ptr(), &mut error) }) {
        Some(id) => java_string(&mut env, &id),
        None => {
            let message = take(error).unwrap_or_else(|| "@err.unexpected".into());
            let _ = env.throw_new("dev/nuvirahub/app/NuviraException", message);
            std::ptr::null_mut()
        }
    }
}

/// Whether `server` is written as a server address (`nuvira_mobile_server_valid`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_serverValid(
    mut env: JNIEnv,
    _: JClass,
    server: JString,
) -> jboolean {
    let server = string(&mut env, &server);
    // SAFETY: a string made above.
    jboolean::from(unsafe { crate::nuvira_mobile_server_valid(server.as_ptr()) })
}

/// Whether `server` answers (`nuvira_mobile_check_server`): null, or the reason as
/// a message key. Blocks up to about 7 s.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_checkServer(
    mut env: JNIEnv,
    _: JClass,
    server: JString,
) -> jstring {
    let server = string(&mut env, &server);
    // SAFETY: a string made above.
    match take(unsafe { crate::nuvira_mobile_check_server(server.as_ptr()) }) {
        Some(reason) => java_string(&mut env, &reason),
        None => std::ptr::null_mut(),
    }
}

/// A share as Kotlin holds it (a `long`).
struct AndroidShare {
    share: Arc<Share>,
    task: tokio::task::JoinHandle<()>,
    bridge: *mut Bridge,
    /// The encoder's SPS and PPS in Annex B (MediaCodec's codec config), put before
    /// every keyframe that comes without them.
    config: Mutex<Vec<u8>>,
}

fn android_share<'a>(handle: jlong) -> Option<&'a AndroidShare> {
    // SAFETY: a handle of shareStart not stopped yet (the Kotlin side forgets it
    // before shareStop), or 0.
    unsafe { (handle as *const AndroidShare).as_ref() }
}

/// Whether an Annex B frame carries its own SPS (NAL type 7).
fn has_sps(annex_b: &[u8]) -> bool {
    annexb::units(annex_b).iter().any(|nal| nal.first().is_some_and(|b| b & 0x1f == 7))
}

/// Starts sharing (registered on `server`, empty: the public server) for one
/// technician with `password`; 0 when it cannot start. Events (`events.rs`) reach
/// `listener.onEvent(json)` from the core's threads until shareStop returns.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareStart(
    mut env: JNIEnv,
    _: JClass,
    server: JString,
    device_name: JString,
    password: JString,
    listener: JObject,
) -> jlong {
    let [server, name, password] = [&server, &device_name, &password].map(|s| string(&mut env, s));
    let password = password.to_string_lossy().into_owned();
    if password.is_empty() {
        return 0;
    }
    let Ok(bridge) = Bridge::new(&mut env, &listener, false) else {
        clear(&mut env);
        return 0;
    };
    let bridge = Box::into_raw(Box::new(bridge));
    let sink = Sink::new(Some(event), bridge.cast());
    let share = Share::new(sink, password, name.to_string_lossy().into_owned(), true);
    let task = runtime().spawn(crate::share::run(share.clone(), server.to_string_lossy().into_owned()));
    Box::into_raw(Box::new(AndroidShare { share, task, bridge, config: Mutex::new(Vec::new()) })) as jlong
}

/// The encoder's codec config (SPS and PPS, Annex B).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareConfig(
    env: JNIEnv,
    _: JClass,
    handle: jlong,
    data: JByteArray,
) {
    let Some(android) = android_share(handle) else { return };
    if let Ok(bytes) = env.convert_byte_array(&data) {
        *android.config.lock().expect("config") = bytes;
    }
}

/// One encoded frame (Annex B) in a direct ByteBuffer, `size` bytes from `offset`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareFrame(
    env: JNIEnv,
    _: JClass,
    handle: jlong,
    buffer: JObject,
    offset: jint,
    size: jint,
    keyframe: jboolean,
    width: jint,
    height: jint,
    capture_us: jlong,
    encode_us: jint,
) {
    let Some(android) = android_share(handle) else { return };
    if !android.share.wants_frames() || offset < 0 || size <= 0 {
        return;
    }
    let buffer = jni::objects::JByteBuffer::from(buffer);
    let (Ok(address), Ok(capacity)) =
        (env.get_direct_buffer_address(&buffer), env.get_direct_buffer_capacity(&buffer))
    else {
        return;
    };
    let (offset, size) = (offset as usize, size as usize);
    if address.is_null() || offset + size > capacity {
        return;
    }
    // SAFETY: inside the direct buffer's capacity, alive during the call.
    let bytes = unsafe { std::slice::from_raw_parts(address.add(offset), size) };
    let keyframe = keyframe != 0;
    let mut data = Vec::with_capacity(size + 64);
    if keyframe && !has_sps(bytes) {
        data.extend_from_slice(&android.config.lock().expect("config"));
    }
    data.extend_from_slice(bytes);
    android.share.push(Frame {
        data,
        keyframe,
        width: width as u32,
        height: height as u32,
        capture_us: capture_us as u64,
        encode_us: encode_us.max(0) as u32,
    });
}

/// Whether a technician is watching (frames are wanted).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareWantsFrames(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
) -> jboolean {
    android_share(handle).is_some_and(|a| a.share.wants_frames()).into()
}

/// Whether the technician may control the phone (the accessibility service is on).
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareControl(
    _: JNIEnv,
    _: JClass,
    handle: jlong,
    on: jboolean,
) {
    if let Some(android) = android_share(handle) {
        android.share.set_control(on != 0);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareChat(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    message: JString,
) {
    let message = string(&mut env, &message).to_string_lossy().into_owned();
    if let Some(android) = android_share(handle)
        && !message.trim().is_empty()
    {
        android.share.send_chat(message);
    }
}

/// Ends the session in progress (the person at the phone); sharing goes on.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareEndSession(_: JNIEnv, _: JClass, handle: jlong) {
    if let Some(android) = android_share(handle) {
        android.share.end_session();
    }
}

/// Stops sharing and frees it: no callback runs after this returns.
#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_nuvirahub_app_Native_shareStop(_: JNIEnv, _: JClass, handle: jlong) {
    if handle == 0 {
        return;
    }
    // SAFETY: a handle of shareStart, stopped once (the Kotlin side forgets it).
    let AndroidShare { share, mut task, bridge, .. } = *unsafe { Box::from_raw(handle as *mut AndroidShare) };
    share.stop.send_replace(true);
    // The viewer gets the close with its reason; at most a few seconds.
    runtime().block_on(async {
        if tokio::time::timeout(std::time::Duration::from_secs(4), &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    });
    share.close();
    // SAFETY: made by shareStart; after close() no callback uses it.
    drop(unsafe { Box::from_raw(bridge) });
}
