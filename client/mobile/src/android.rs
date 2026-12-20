//! Android: the same core for the Kotlin app (`mobile/android`, class
//! `dev.nuvirahub.app.Native`) through JNI. Every function here wraps one of the
//! C functions of `lib.rs`; the viewer's callbacks reach a Kotlin listener
//! (`ViewListener`: `onEvent(json)`, `onFrame(annexB, sps, pps, keyframe)`).
//!
//! Frames go to Kotlin in Annex B (start codes), as MediaCodec takes them; SPS and
//! PPS apart too, without start codes, when the frame brings them (the decoder is
//! made, or made again, with them).

use std::ffi::{CStr, CString, c_char, c_void};

use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::signature::{Primitive, ReturnType};
use jni::sys::{jboolean, jfloat, jint, jlong, jstring};
use jni::{JNIEnv, JavaVM};

use crate::{NuviraView, annexb};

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
    on_frame: jni::objects::JMethodID,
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
                bridge.on_frame,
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
    let bridge = (|| -> jni::errors::Result<Bridge> {
        let class = env.get_object_class(&listener)?;
        Ok(Bridge {
            vm: env.get_java_vm()?,
            on_event: env.get_method_id(&class, "onEvent", "(Ljava/lang/String;)V")?,
            on_frame: env.get_method_id(&class, "onFrame", "([B[B[BZ)V")?,
            listener: env.new_global_ref(&listener)?,
        })
    })();
    let Ok(bridge) = bridge else {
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
