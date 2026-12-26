//! One technician's session with the phone: the same handshake as the desktop
//! agent (`nuvira-agent`, `connected.rs`): Hello both ways, the password, then
//! the video format, the permissions (keyboard and mouse only while the phone may
//! be controlled, Android; all else off) and the video stream. Ping, keyframe
//! requests and chat are answered; the viewer's input goes to the app as events
//! while control is allowed; everything else a viewer may send is ignored.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use nuvira_proto::v1::{
    Auth, AuthResult, Chat, Codec, ControlMessage, Hello, InputEvent, Permissions, Pong, VideoFormat,
    VideoFrame, control_message::Msg,
};
use nuvira_transport::identity::Identity;
use nuvira_transport::p2p::Route;
use nuvira_transport::{FramedRecv, FramedSend};
use tokio::sync::mpsc;
use tracing::info;

use crate::events::Event;
use crate::share::{FRAME_QUEUE_LEN, Frame, MAX_WRONG, Share};

/// Each step of the handshake must come within this time (as the desktop agent).
const HANDSHAKE_READ: Duration = Duration::from_secs(10);
/// Largest control message before the password is right (as the desktop agent).
const HANDSHAKE_MESSAGE_LIMIT: usize = 64 * 1024;
/// Input events read ahead of the app (a burst of pointer moves).
const INPUT_QUEUE_LEN: usize = 256;
/// The first picture after the viewer is admitted (the encoder sends a keyframe).
const FIRST_FRAME: Duration = Duration::from_secs(15);
/// Message keys the viewers translate (`client/i18n`).
pub const WRONG_PASSWORD: &str = "@agent.wrong_password";
pub const BUSY: &str = "@agent.busy";
pub const ENDED_AT_COMPUTER: &str = "@agent.ended_at_computer";

/// A viewer that got a route: waits for its connection, then serves it.
pub async fn relayed(share: &Share, identity: &Identity, route: &Route) -> Result<()> {
    // Counted as an attempt until the password is checked (or the session fails).
    let mut attempt = Attempt(Some(share));
    let endpoint = nuvira_transport::p2p::agent_endpoint(identity, route).await?;
    // The viewer may open several connections (direct and through the relay): the
    // one it opens the control channel on counts; it closes the others itself.
    let (tx, mut rx) = mpsc::channel(2);
    let acceptor = {
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    if let Ok(streams) = conn.accept_bi().await {
                        let _ = tx.send((conn, streams)).await;
                    }
                });
            }
        })
    };
    let connected = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await;
    acceptor.abort();
    let (conn, streams) = connected
        .map_err(|_| anyhow!("the viewer did not connect within 20 s"))?
        .context("endpoint closed")?;
    let remote = nuvira_transport::p2p::canonical(conn.remote_address());
    let direct = remote != route.relay;
    info!("viewer connected {} ({remote})", if direct { "directly" } else { "through the relay" });

    let shows_end = AtomicBool::new(false);
    let admitted = AtomicBool::new(false);
    let watch = nuvira_transport::liveness::watch(&conn, nuvira_transport::liveness::PEER_SILENCE_LIMIT);
    let mut end = share.end.subscribe();
    let mut stop = share.stop.subscribe();
    let (result, at_phone) = {
        let run = serve(share, &conn, streams, direct, &shows_end, &admitted, &mut attempt);
        tokio::select! {
            r = run => (watch.result(r), false),
            _ = end.changed() => (Ok(()), true),
            _ = stop.wait_for(|s| *s) => (Ok(()), true),
        }
    };
    drop(attempt);
    let reason = close_reason(&result, at_phone, shows_end.load(Ordering::Relaxed));
    release(share, admitted.load(Ordering::Relaxed), &reason);
    endpoint.close(0u32.into(), reason.as_bytes());
    let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.wait_idle()).await;
    info!(reason, "session ended");
    result
}

/// After a session: an admitted viewer gives back the screen, the chat and the
/// phone (free again). Any other (wrong password, gave up) owns none of them: they
/// belong to the viewer admitted meanwhile, whose session goes on.
///
/// The app hears of the end before the phone is free: only then can the next viewer
/// be admitted ([`admit`]), so its `Connected` always comes after this `Ended`.
fn release(share: &Share, admitted: bool, reason: &str) {
    if admitted {
        share.stop_frames();
        share.chat.lock().expect("chat").take();
        share.emit(Event::Ended { reason: reason.into() });
        share.busy.store(false, Ordering::Release);
    }
}

/// What the viewer is told when the connection closes: a message key of the
/// error, the person at the phone, or a plain end (as `nuvira-agent`'s `ending.rs`).
fn close_reason(result: &Result<()>, at_phone: bool, shows_end: bool) -> String {
    match result {
        Ok(()) if at_phone && shows_end => ENDED_AT_COMPUTER.into(),
        Ok(()) => "end of session".into(),
        Err(e) => e
            .chain()
            .map(|c| c.to_string())
            .find(|m| m.starts_with('@'))
            .unwrap_or_else(|| "end of session".into()),
    }
}

/// Frees the attempt's slot once, when dropped or when the password is decided.
struct Attempt<'a>(Option<&'a Share>);

impl Attempt<'_> {
    fn done(&mut self) {
        if let Some(share) = self.0.take() {
            share.attempts.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.done();
    }
}

fn control(msg: Msg) -> ControlMessage {
    ControlMessage { msg: Some(msg) }
}

/// The phone's Hello: a password, the screen and chat; typed characters where
/// the phone can be controlled (`input`, Android: its keyboard layout is not the
/// technician's, so characters and not keys).
pub fn local_hello(device_name: &str, input: bool) -> Hello {
    Hello {
        protocol_version: nuvira_proto::PROTOCOL_VERSION,
        device_name: device_name.into(),
        os: std::env::consts::OS.into(),
        app_version: env!("CARGO_PKG_VERSION").into(),
        password_required: true,
        end_reason: true,
        text: input,
        ..Default::default()
    }
}

/// The technician sees the screen and chats; keyboard and mouse while `control`.
fn permissions(control: bool) -> Permissions {
    Permissions { input: control, ..Default::default() }
}

/// A viewer's input event as the app takes it; `None` for what a phone ignores.
fn input_event(event: InputEvent) -> Option<Event> {
    use nuvira_proto::v1::input_event::Event as In;
    Some(match event.event? {
        In::MouseMove(m) if m.x.is_finite() && m.y.is_finite() => {
            Event::Pointer { x: m.x.clamp(0.0, 1.0), y: m.y.clamp(0.0, 1.0) }
        }
        In::MouseButton(b) => Event::Button { button: b.button, down: b.down },
        In::MouseWheel(w) => Event::Wheel { dx: w.dx, dy: w.dy },
        In::Key(k) => Event::Key { code: k.code, down: k.down },
        In::Text(t) if !t.text.is_empty() => Event::Text { text: t.text },
        _ => return None,
    })
}

/// Constant-time comparison (does not reveal how many leading characters are right).
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn read_control(rx: &mut FramedRecv, what: &str) -> Result<Msg> {
    let read = tokio::time::timeout(HANDSHAKE_READ, rx.recv::<ControlMessage>())
        .await
        .map_err(|_| anyhow!("no {what} from the viewer within {} s", HANDSHAKE_READ.as_secs()))?;
    match read? {
        Some(ControlMessage { msg: Some(msg) }) => Ok(msg),
        _ => bail!("no {what} from the viewer"),
    }
}

/// Whether the viewer may in: the password of this share, and no other viewer
/// admitted. The error is the reason told to the viewer.
fn admit(share: &Share, auth: &Auth) -> Result<(), &'static str> {
    if share.locked() {
        return Err(BUSY);
    }
    if auth.password.is_empty() || !same_secret(&auth.password, &share.password) {
        if share.wrong.fetch_add(1, Ordering::Relaxed) + 1 == MAX_WRONG {
            share.emit(Event::Locked);
        }
        return Err(WRONG_PASSWORD);
    }
    if share.busy.swap(true, Ordering::AcqRel) {
        return Err(BUSY);
    }
    Ok(())
}

async fn serve(
    share: &Share,
    conn: &quinn::Connection,
    (send, recv): (quinn::SendStream, quinn::RecvStream),
    direct: bool,
    shows_end: &AtomicBool,
    admitted: &AtomicBool,
    attempt: &mut Attempt<'_>,
) -> Result<()> {
    let mut ctrl_tx = FramedSend::new(send);
    let mut ctrl_rx = FramedRecv::with_limit(recv, HANDSHAKE_MESSAGE_LIMIT);
    let Msg::Hello(hello) = read_control(&mut ctrl_rx, "Hello").await? else {
        bail!("the viewer did not introduce itself");
    };
    info!(device = hello.device_name, os = hello.os, version = hello.app_version, "viewer");
    if hello.protocol_version < nuvira_proto::MIN_PROTOCOL_VERSION {
        bail!("viewer protocol version not supported: {}", hello.protocol_version);
    }
    shows_end.store(hello.end_reason, Ordering::Relaxed);
    ctrl_tx.send(&control(Msg::Hello(local_hello(&share.device_name, share.input)))).await?;
    let Msg::Auth(auth) = read_control(&mut ctrl_rx, "password").await? else {
        bail!("the viewer did not send the password");
    };
    let verdict = admit(share, &auth);
    attempt.done();
    if let Err(reason) = verdict {
        ctrl_tx.send(&control(Msg::AuthResult(AuthResult { ok: false, message: reason.into() }))).await?;
        // The reason must reach the viewer before the connection closes; longer
        // after a wrong password, against rapid-fire attempts.
        let pause = if reason == WRONG_PASSWORD { 2000 } else { 500 };
        tokio::time::sleep(Duration::from_millis(pause)).await;
        bail!("{reason}");
    }
    admitted.store(true, Ordering::Relaxed);
    ctrl_tx.send(&control(Msg::AuthResult(AuthResult { ok: true, message: String::new() }))).await?;
    ctrl_rx.set_limit(nuvira_proto::framing::MAX_MESSAGE_LEN);
    share.emit(Event::Connected { viewer: hello.device_name.clone(), direct });

    let (frame_tx, mut frame_rx) = mpsc::channel::<Frame>(FRAME_QUEUE_LEN);
    share.start_frames(frame_tx);
    let first = tokio::time::timeout(FIRST_FRAME, frame_rx.recv())
        .await
        .map_err(|_| anyhow!("no picture of the screen within {} s", FIRST_FRAME.as_secs()))?
        .context("frames stopped")?;
    let mut size = (first.width, first.height);
    ctrl_tx.send(&video_format(size)).await?;
    let mut allowed = share.control.subscribe();
    let on = *allowed.borrow_and_update();
    ctrl_tx.send(&control(Msg::Permissions(permissions(on)))).await?;
    // The viewer's first unidirectional stream is its input (as with the desktop
    // agent): read by a task of its own, handed over here.
    let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(INPUT_QUEUE_LEN);
    let mut input_tx = share.input.then_some(input_tx);
    let (chat_tx, mut chat_rx) = mpsc::unbounded_channel();
    *share.chat.lock().expect("chat") = Some(chat_tx);
    let mut video_tx = FramedSend::new(conn.open_uni().await?);
    let mut seq = 0u64;
    video_tx.send(&video_frame(first, &mut seq)).await?;
    loop {
        tokio::select! {
            frame = frame_rx.recv() => {
                let frame = frame.context("frames stopped")?;
                // Turned: the new size first (the keyframe carries the new SPS).
                if (frame.width, frame.height) != size {
                    size = (frame.width, frame.height);
                    ctrl_tx.send(&video_format(size)).await?;
                }
                video_tx.send(&video_frame(frame, &mut seq)).await?;
            }
            msg = ctrl_rx.recv::<ControlMessage>() => match msg? {
                None => return Ok(()),
                Some(ControlMessage { msg: Some(Msg::Ping(ping)) }) => {
                    let pong = Pong { ping_sent_us: ping.sent_us, agent_us: nuvira_proto::now_us() };
                    ctrl_tx.send(&control(Msg::Pong(pong))).await?;
                }
                Some(ControlMessage { msg: Some(Msg::RequestKeyframe(_)) }) => share.ask_keyframe(),
                Some(ControlMessage { msg: Some(Msg::Chat(chat)) }) => share.emit(Event::Chat { text: chat.text }),
                Some(_) => {}
            },
            Ok(()) = allowed.changed() => {
                let on = *allowed.borrow_and_update();
                info!(on, "control of the phone");
                ctrl_tx.send(&control(Msg::Permissions(permissions(on)))).await?;
            }
            Some(event) = input_rx.recv() => {
                if *allowed.borrow()
                    && let Some(event) = input_event(event)
                {
                    share.emit(event);
                }
            }
            Some(text) = chat_rx.recv() => {
                ctrl_tx.send(&control(Msg::Chat(Chat { text }))).await?;
            }
            // Any other stream the viewer opens (the input one too, where the phone
            // cannot be controlled): read and thrown away (nothing is offered), so
            // that the viewer never waits on it.
            uni = conn.accept_uni() => {
                let mut stream = uni?;
                if let Some(tx) = input_tx.take() {
                    tokio::spawn(async move {
                        let mut rx = FramedRecv::with_limit(stream, HANDSHAKE_MESSAGE_LIMIT);
                        while let Ok(Some(event)) = rx.recv::<InputEvent>().await {
                            if tx.send(event).await.is_err() {
                                break;
                            }
                        }
                    });
                } else {
                    tokio::spawn(async move {
                        while let Ok(Some(_)) = stream.read_chunk(64 * 1024, false).await {}
                    });
                }
            }
        }
    }
}

fn video_format((width, height): (u32, u32)) -> ControlMessage {
    control(Msg::VideoFormat(VideoFormat { codec: Codec::H264 as i32, width, height }))
}

fn video_frame(frame: Frame, seq: &mut u64) -> VideoFrame {
    *seq += 1;
    let encoded_us = nuvira_proto::now_us();
    VideoFrame {
        seq: *seq,
        capture_us: frame.capture_us,
        encode_us: frame.encode_us,
        keyframe: frame.keyframe,
        data: frame.data,
        encoded_us,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Sink;

    #[test]
    fn the_password_lets_one_viewer_in() {
        let share = Share::new(Sink::none(), "abcd2345".into(), "phone".into(), false);
        let auth = |p: &str| Auth { password: p.into(), ..Default::default() };
        assert_eq!(admit(&share, &auth("")), Err(WRONG_PASSWORD));
        assert_eq!(admit(&share, &auth("abcd2346")), Err(WRONG_PASSWORD));
        assert_eq!(admit(&share, &auth("abcd2345")), Ok(()));
        // A second viewer with the right password: busy.
        assert_eq!(admit(&share, &auth("abcd2345")), Err(BUSY));
    }

    #[test]
    fn a_wrong_password_leaves_the_admitted_session_alone() {
        let share = Share::new(Sink::none(), "abcd2345".into(), "phone".into(), false);
        let auth = |p: &str| Auth { password: p.into(), ..Default::default() };
        assert_eq!(admit(&share, &auth("abcd2345")), Ok(()));
        let (frame_tx, _frame_rx) = mpsc::channel(FRAME_QUEUE_LEN);
        share.start_frames(frame_tx);
        let (chat_tx, _chat_rx) = mpsc::unbounded_channel();
        *share.chat.lock().unwrap() = Some(chat_tx);
        // Another viewer tries meanwhile and fails, its session ends.
        assert_eq!(admit(&share, &auth("wrong")), Err(WRONG_PASSWORD));
        release(&share, false, "");
        assert!(share.frames.lock().unwrap().is_some());
        assert!(share.chat.lock().unwrap().is_some());
        assert!(share.busy.load(Ordering::Relaxed));
        // The admitted viewer leaves: all given back.
        release(&share, true, "");
        assert!(share.frames.lock().unwrap().is_none());
        assert!(share.chat.lock().unwrap().is_none());
        assert!(!share.busy.load(Ordering::Relaxed));
    }

    #[test]
    fn the_app_hears_of_the_end_before_the_next_viewer_can_enter() {
        use std::ffi::{CStr, c_char, c_void};
        use std::sync::{Arc, Mutex, OnceLock};
        /// The events with whether the phone was still taken at each.
        #[derive(Default)]
        struct Seen {
            share: OnceLock<Arc<Share>>,
            events: Mutex<Vec<(String, bool)>>,
        }
        extern "C" fn note(context: *mut c_void, json: *const c_char) {
            // SAFETY: `seen` below outlives the share's last event; a JSON string.
            let (seen, json) = unsafe { (&*(context as *const Seen), CStr::from_ptr(json)) };
            let busy = seen.share.get().unwrap().busy.load(Ordering::Relaxed);
            seen.events.lock().unwrap().push((json.to_str().unwrap().into(), busy));
        }
        let seen = Seen::default();
        let sink = Sink::new(Some(note), &raw const seen as *mut c_void);
        let share = Share::new(sink, "abcd2345".into(), "phone".into(), false);
        assert!(seen.share.set(share.clone()).is_ok());
        let auth = Auth { password: "abcd2345".into(), ..Default::default() };
        assert_eq!(admit(&share, &auth), Ok(()));
        // A viewer that was never admitted ends in silence.
        release(&share, false, "@agent.busy");
        assert!(seen.events.lock().unwrap().is_empty());
        release(&share, true, "end of session");
        let ended = (r#"{"type":"ended","reason":"end of session"}"#.to_string(), true);
        assert_eq!(*seen.events.lock().unwrap(), [ended]);
        assert_eq!(admit(&share, &auth), Ok(()));
        // Nothing after the share is closed.
        share.close();
        release(&share, true, "end of session");
        assert_eq!(seen.events.lock().unwrap().len(), 1);
    }

    #[test]
    fn too_many_wrong_passwords_lock_the_share() {
        let share = Share::new(Sink::none(), "abcd2345".into(), "phone".into(), false);
        let wrong = Auth { password: "x".into(), ..Default::default() };
        for _ in 0..MAX_WRONG {
            assert_eq!(admit(&share, &wrong), Err(WRONG_PASSWORD));
        }
        let right = Auth { password: "abcd2345".into(), ..Default::default() };
        assert_eq!(admit(&share, &right), Err(BUSY));
    }

    #[test]
    fn close_reasons() {
        assert_eq!(close_reason(&Ok(()), true, true), ENDED_AT_COMPUTER);
        assert_eq!(close_reason(&Ok(()), true, false), "end of session");
        assert_eq!(close_reason(&Err(anyhow!("{WRONG_PASSWORD}")), false, true), WRONG_PASSWORD);
        assert_eq!(close_reason(&Err(anyhow!("network")), false, true), "end of session");
    }

    #[test]
    fn the_hello_offers_the_screen_only() {
        let hello = local_hello("iPhone", false);
        assert!(hello.password_required && hello.end_reason);
        assert!(!hello.text && !hello.file_manager && !hello.clipboard_files && !hello.video_datagrams);
        assert_eq!(permissions(false), Permissions::default());
        // Android: characters typed, keyboard and mouse while control is allowed.
        assert!(local_hello("Pixel", true).text);
        assert_eq!(permissions(true), Permissions { input: true, ..Default::default() });
    }

    #[test]
    fn control_needs_a_phone_that_takes_input() {
        let ios = Share::new(Sink::none(), "pw".into(), "iPhone".into(), false);
        ios.set_control(true);
        assert!(!*ios.control.borrow());
        let android = Share::new(Sink::none(), "pw".into(), "Pixel".into(), true);
        android.set_control(true);
        assert!(*android.control.borrow());
        android.set_control(false);
        assert!(!*android.control.borrow());
        // The same again is no change for the session.
        let seen = android.control.subscribe();
        android.set_control(false);
        assert!(!seen.has_changed().unwrap());
        android.set_control(true);
        assert!(seen.has_changed().unwrap());
    }

    #[test]
    fn input_events_for_the_app() {
        use nuvira_proto::v1::{MouseMove, SecureAttention, Text, input_event::Event as In};
        let event = |e| InputEvent { event: Some(e) };
        assert_eq!(
            input_event(event(In::MouseMove(MouseMove { x: 1.5, y: -0.5 }))),
            Some(Event::Pointer { x: 1.0, y: 0.0 })
        );
        assert_eq!(input_event(event(In::MouseMove(MouseMove { x: f32::NAN, y: 0.5 }))), None);
        assert_eq!(input_event(event(In::SecureAttention(SecureAttention {}))), None);
        assert_eq!(input_event(event(In::Text(Text { text: String::new() }))), None);
        assert_eq!(
            input_event(event(In::Text(Text { text: "è".into() }))),
            Some(Event::Text { text: "è".into() })
        );
        assert_eq!(input_event(InputEvent { event: None }), None);
    }
}
