//! Shared sessions: more viewers on the computer of a session in progress.
//!
//! A second technician (at most [`MAX_GUESTS`]) reaches the computer while someone
//! is already connected: they go through the same access control (password,
//! confirmation by the person at the PC), then see the same picture and use the
//! same keyboard and mouse, and hear the same sound (each with its own mute
//! button). The rest of the session (files, clipboard, terminal, tunnels,
//! printing, recording, privacy mode, the screen and its resolution) stays with
//! the first viewer, and the agent says so in its Hello:
//! any viewer works as a guest, older ones too. The guests leave when the first
//! viewer's session ends.
//!
//! The encoder runs once: its frames are copied to each guest. A guest that cannot
//! keep up loses frames, waits for the next keyframe and asks for one (every 2 s at
//! most); the bitrate follows the first viewer's network.
//!
//! Handing over: the first viewer can give the session to a guest that can take
//! it over (`Hello.handover`). The guest gets a token valid once, for a minute and
//! for its own device only; the session ends for everyone, and the guest connects
//! again with the token as the first viewer, without the person at the PC being
//! asked again ([`Handover`], checked by the `Gate`).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use nuvira_proto::v1::{
    AuthResult, ControlMessage, Guests, HandedOver, Hello, InputEvent, Pong, VideoFrame, control_message::Msg,
};
use tokio::sync::{broadcast, oneshot, watch};
use nuvira_transport::{Connection, FramedRecv, FramedSend};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{AgentEvent, Gate, SessionContext, WRONG_PASSWORD, control, local_hello, switches, video_format};

/// Viewers that can join a session besides the one who started it.
pub const MAX_GUESTS: usize = 3;

/// What goes to a guest from the session.
enum ToGuest {
    Frame(VideoFrame),
    /// The first viewer chose another screen, or its resolution changed.
    Format(nuvira_capture::Display),
}

struct Guest {
    id: u64,
    name: String,
    /// Its device's ID (the server's), which a handover is bound to.
    viewer_id: String,
    /// It can take the session over (`Hello.handover`).
    takes_over: bool,
    /// Not allowed by its access profile (`Gate::profile_off`).
    profile_off: u16,
    /// Where its handover token goes.
    handover: Option<oneshot::Sender<HandedOver>>,
    tx: mpsc::Sender<ToGuest>,
    /// Frames were dropped: the next ones are useless until a keyframe.
    lost: Arc<AtomicBool>,
    /// The releases of the keys and buttons it holds down.
    held: Vec<InputEvent>,
}

/// Most keys and buttons noted as held by a guest: more than a keyboard has.
const MAX_HELD: usize = 256;

/// The release of a key or button event, and whether the event presses it.
fn release_of(event: &InputEvent) -> Option<(InputEvent, bool)> {
    use nuvira_proto::v1::input_event::Event;
    let (release, down) = match event.event.as_ref()? {
        Event::Key(k) => (Event::Key(nuvira_proto::v1::Key { down: false, ..k.clone() }), k.down),
        Event::MouseButton(b) => {
            (Event::MouseButton(nuvira_proto::v1::MouseButton { down: false, ..*b }), b.down)
        }
        _ => return None,
    };
    Some((InputEvent { event: Some(release) }, down))
}

/// A session handed over to a guest: whoever presents `token` from `viewer_id`
/// within [`HANDOVER_VALID`] starts a session as its first viewer, once.
pub struct Handover {
    pub viewer_id: String,
    pub token: String,
    pub at: Instant,
    /// Not allowed by the profile whose password the guest gave
    /// (`Gate::profile_off`): its session as first viewer does not get it either.
    pub profile_off: u16,
    /// What the person at the PC had switched off in the session handed over.
    pub off: u16,
}

pub const HANDOVER_VALID: Duration = Duration::from_secs(60);

/// The session in progress, as guests see it (`SessionContext::shared`).
pub struct Shared {
    /// The keyframe request of the session's encoder.
    keyframe: Arc<AtomicBool>,
    last_key: Mutex<Option<Instant>>,
    display: Mutex<nuvira_capture::Display>,
    guests: Mutex<Vec<Guest>>,
    next_id: AtomicU64,
    /// The guests' keyboard and mouse, into the session's input (its switch and
    /// the first viewer's injector apply).
    input: mpsc::Sender<InputEvent>,
    /// The keyboard and mouse can be used in this session at all.
    input_offered: bool,
    events: mpsc::UnboundedSender<AgentEvent>,
    /// The guests, for the first viewer (`Guests` control message).
    names: tokio::sync::watch::Sender<Guests>,
    /// The computer's sound is sent in this session (the first viewer plays it).
    pub audio_offered: bool,
    /// The sound packets as sent to the first viewer (datagrams), for the guests.
    audio: broadcast::Sender<Arc<Vec<u8>>>,
    /// Guests that want the sound: the capture runs while the first viewer or one
    /// of them does.
    listeners: watch::Sender<usize>,
    /// The pointer comes apart from the picture in this session (Hello.cursor).
    cursor_offered: bool,
}

impl Shared {
    pub fn new(
        keyframe: Arc<AtomicBool>,
        display: nuvira_capture::Display,
        input: mpsc::Sender<InputEvent>,
        input_offered: bool,
        events: mpsc::UnboundedSender<AgentEvent>,
        audio_offered: bool,
        cursor_offered: bool,
    ) -> Self {
        Self {
            keyframe,
            last_key: Mutex::new(None),
            display: Mutex::new(display),
            guests: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            input,
            input_offered,
            events,
            names: tokio::sync::watch::channel(Guests::default()).0,
            audio_offered,
            audio: broadcast::channel(64).0,
            listeners: watch::channel(0).0,
            cursor_offered,
        }
    }

    /// A sound packet as sent to the first viewer, for the guests.
    pub fn audio_packet(&self, datagram: &Arc<Vec<u8>>) {
        let _ = self.audio.send(datagram.clone());
    }

    /// How many guests want the sound, at every change.
    pub fn listeners(&self) -> watch::Receiver<usize> {
        self.listeners.subscribe()
    }

    fn listen(&self, on: bool) {
        self.listeners.send_modify(|n| *n = if on { *n + 1 } else { n.saturating_sub(1) });
    }

    /// The guests at every change, for the first viewer.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Guests> {
        self.names.subscribe()
    }

    /// The app and the first viewer learn who is in the session.
    fn tell(&self, guests: Guests) {
        let names = guests.names.clone();
        self.names.send_replace(guests);
        let _ = self.events.send(AgentEvent::Guests { names });
    }

    /// Hands the session over to guest `id`, if it can take it over: its token is
    /// sent to it. Returns what its new session is let in with (`off`: what the
    /// person at the PC has switched off) and its name.
    pub fn hand_over(&self, id: u64, from: &str, off: u16) -> Option<(Handover, String)> {
        let mut guests = self.guests.lock().expect("guests");
        let guest = guests.iter_mut().find(|g| g.id == id && g.takes_over)?;
        let token = crate::random_password() + &crate::random_password() + &crate::random_password();
        let given = HandedOver { token: token.clone(), from: from.to_string(), to: String::new() };
        guest.handover.take()?.send(given).ok()?;
        let profile_off = guest.profile_off;
        let viewer_id = guest.viewer_id.clone();
        Some((Handover { viewer_id, token, at: Instant::now(), profile_off, off }, guest.name.clone()))
    }

    /// A frame sent to the first viewer: a copy to every guest.
    pub fn frame(&self, frame: &VideoFrame) {
        let mut guests = self.guests.lock().expect("guests");
        if guests.is_empty() {
            return;
        }
        let before = guests.len();
        guests.retain(|g| match g.tx.try_send(ToGuest::Frame(frame.clone())) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                g.lost.store(true, Ordering::Relaxed);
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
        let lost = guests.iter().any(|g| g.lost.load(Ordering::Relaxed));
        let changed = guests.len() != before;
        let names = changed.then(|| names(&guests));
        drop(guests);
        if lost {
            self.request_keyframe();
        }
        if let Some(names) = names {
            self.tell(names);
        }
    }

    /// The picture changed size or screen.
    pub fn set_display(&self, display: &nuvira_capture::Display) {
        *self.display.lock().expect("display") = display.clone();
        for g in self.guests.lock().expect("guests").iter() {
            // A new stream starts with a keyframe: what was waiting is useless.
            g.lost.store(true, Ordering::Relaxed);
            let _ = g.tx.try_send(ToGuest::Format(display.clone()));
        }
    }

    /// A keyframe for a guest that joined or lost frames: every 2 s at most, so that
    /// a slow guest does not fill the first viewer's network with keyframes.
    fn request_keyframe(&self) {
        let mut last = self.last_key.lock().expect("keyframe");
        if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
            *last = Some(Instant::now());
            self.keyframe.store(true, Ordering::Relaxed);
        }
    }

    fn join(&self, name: String, viewer_id: String, takes_over: bool, profile_off: u16) -> Joined {
        let (tx, rx) = mpsc::channel(8);
        let (handover_tx, handover) = oneshot::channel();
        let lost = Arc::new(AtomicBool::new(true));
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let names = {
            let mut guests = self.guests.lock().expect("guests");
            let handover = Some(handover_tx);
            let (lost, held) = (lost.clone(), Vec::new());
            guests.push(Guest { id, name, viewer_id, takes_over, profile_off, handover, tx, lost, held });
            names(&guests)
        };
        self.tell(names);
        *self.last_key.lock().expect("keyframe") = None;
        self.request_keyframe();
        Joined { id, frames: rx, lost, handover }
    }

    fn leave(&self, id: u64) {
        let (names, held) = {
            let mut guests = self.guests.lock().expect("guests");
            let gone = guests.iter().position(|g| g.id == id).map(|i| guests.remove(i));
            let mut held = gone.map(|g| g.held).unwrap_or_default();
            held.retain(|h| !guests.iter().any(|g| g.held.contains(h)));
            (names(&guests), held)
        };
        self.release(held);
        self.tell(names);
    }

    /// An event of guest `id` into the session's input, waiting while that is full.
    async fn guest_input(&self, id: u64, event: InputEvent) {
        let change = release_of(&event);
        // Noted before a press goes and forgotten after a release went: a guest
        // cut off while waiting here still has its key released.
        if let Some((release, true)) = &change {
            self.with_held(id, |held| {
                if held.len() < MAX_HELD && !held.contains(release) {
                    held.push(release.clone());
                }
            });
        }
        let _ = self.input.send(event).await;
        if let Some((release, false)) = &change {
            self.with_held(id, |held| held.retain(|h| h != release));
        }
    }

    fn with_held(&self, id: u64, change: impl FnOnce(&mut Vec<InputEvent>)) {
        if let Some(g) = self.guests.lock().expect("guests").iter_mut().find(|g| g.id == id) {
            change(&mut g.held);
        }
    }

    /// Lets go of what a guest that left still held, for everyone.
    fn release(&self, held: Vec<InputEvent>) {
        let mut waiting = Vec::new();
        for event in held {
            if let Err(mpsc::error::TrySendError::Full(event)) = self.input.try_send(event) {
                waiting.push(event);
            }
        }
        // The queue is full: sent as it empties (this runs in a drop, which cannot wait).
        if !waiting.is_empty()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let input = self.input.clone();
            rt.spawn(async move {
                for event in waiting {
                    let _ = input.send(event).await;
                }
            });
        }
    }

    fn full(&self) -> bool {
        self.guests.lock().expect("guests").len() >= MAX_GUESTS
    }

    /// The session ends: the guests' channels close, and their sessions with them.
    pub fn end(&self) {
        self.guests.lock().expect("guests").clear();
    }
}

/// A guest's place in the session.
struct Joined {
    id: u64,
    frames: mpsc::Receiver<ToGuest>,
    lost: Arc<AtomicBool>,
    handover: oneshot::Receiver<HandedOver>,
}

fn names(guests: &[Guest]) -> Guests {
    Guests {
        names: guests.iter().map(|g| g.name.clone()).collect(),
        ids: guests.iter().map(|g| g.id).collect(),
        can_take_over: guests.iter().map(|g| g.takes_over).collect(),
    }
}

/// Ends the sharing of the session however it ends (`SessionContext::shared`).
pub struct EndShared<'a>(pub Option<&'a SessionContext>);

impl Drop for EndShared<'_> {
    fn drop(&mut self) {
        if let Some(ctx) = self.0
            && let Some(shared) = ctx.shared.lock().expect("shared").take()
        {
            shared.end();
        }
    }
}

/// Whether a request can join the session in progress.
pub fn can_join(ctx: &SessionContext) -> bool {
    ctx.shared.lock().expect("shared").as_ref().is_some_and(|s| !s.full())
}

/// A guest's session, its connection open: access control, then the picture and
/// the input until either side ends it or the first viewer's session ends.
pub async fn guest_session(
    conn: Connection,
    (send, recv): (quinn::SendStream, quinn::RecvStream),
    gate: &Gate<'_>,
) -> Result<()> {
    let mut ctrl_tx = FramedSend::new(send);
    // Small messages only until the viewer has authenticated.
    let mut ctrl_rx = FramedRecv::with_limit(recv, crate::HANDSHAKE_MESSAGE_LIMIT);
    let hello = crate::read_hello(&mut ctrl_rx, "viewer joining the session in progress").await?;
    gate.refuse_reopen(&hello)?;
    let closing = crate::reopen::closing_refusal(hello.waits_while_closing);
    // The session in progress is closing (its first viewer vanished): not joined
    // to it, before the password; a viewer that waits asks again and then gets a
    // session of its own (docs/39-shared-sessions.md).
    if crate::reopen::previous_closing(&gate.ctx.hosts).await {
        info!(
            viewer = gate.request.viewer_id,
            "the session in progress is closing (its viewer is silent): refused, {closing}"
        );
        bail!(closing);
    }
    let policy = gate.policy();
    let Some(shared) = gate.ctx.shared.lock().expect("shared").clone() else {
        // Ended meanwhile: one that waits asks again and gets a session of its own.
        if gate.ctx.busy.load(Ordering::Relaxed) == 0 {
            info!("the session in progress ended meanwhile: refused, {closing}");
            bail!(closing);
        }
        bail!("@agent.busy");
    };
    let input = shared.input_offered && !policy.no_input;
    // The sound where the first viewer has it, and this one plays it.
    let audio = shared.audio_offered && hello.audio && !policy.no_audio && conn.max_datagram_size().is_some();
    // The pointer apart, to a guest that draws it; one that cannot gets it in the
    // picture (for everyone, while it stays).
    let cursor = shared.cursor_offered && hello.cursor;
    let cursor_cache = cursor && hello.cursor_cache;
    let answer = Hello {
        password_required: true,
        text: input,
        audio,
        cursor,
        cursor_cache,
        // As for the first viewer: no Ctrl+Alt+Del button where it can do nothing.
        no_secure_attention: cfg!(windows) && !nuvira_input::secure_attention_available(),
        ..local_hello()
    };
    ctrl_tx.send(&control(Msg::Hello(answer))).await?;
    let given = crate::read_auth(&mut ctrl_rx).await?;
    // The first viewer reconnecting after a loss its agent has not seen yet (its
    // session still runs here): told to wait like a newcomer, it asks again and
    // reopens its session once this one has ended (`resume`).
    if !given.resume.is_empty() && gate.ctx.resume.still_running(&gate.request.viewer_id) {
        info!(viewer = gate.request.viewer_id, "its own session is still ending here: refused for now, {closing}");
        bail!(closing);
    }
    // Only the first viewer has a terminal; a recording required by the rules cannot
    // be made by a guest.
    let refused = if hello.terminal_only {
        Some("@agent.busy")
    } else if policy.record_always {
        Some("@agent.recording_required")
    } else {
        None
    };
    let verdict = match refused {
        Some(reason) => Err(reason.to_string()),
        None => {
            crate::authorize_with_code(
                gate,
                given,
                hello.two_factor,
                hello.protocol_version,
                &mut ctrl_tx,
                &mut ctrl_rx,
            )
            .await?
        }
    };
    // The session may have ended while the person at the PC was asked.
    let verdict = verdict.and_then(|()| match gate.ctx.shared.lock().expect("shared").as_ref() {
        Some(s) if Arc::ptr_eq(s, &shared) && !s.full() => Ok(()),
        _ => Err("@agent.busy".to_string()),
    });
    let (ok, message) = match &verdict {
        Ok(()) => (true, String::new()),
        Err(reason) => (false, reason.clone()),
    };
    ctrl_tx.send(&control(Msg::AuthResult(AuthResult { ok, message }))).await?;
    if let Err(reason) = verdict {
        // Refused without checking the password: no longer pause (see run_session).
        let checked = !gate.throttled.load(Ordering::Relaxed);
        let pause = if reason == WRONG_PASSWORD && checked { 2000 } else { 500 };
        tokio::time::sleep(Duration::from_millis(pause)).await;
        bail!("{reason}");
    }
    ctrl_rx.set_limit(nuvira_proto::framing::MAX_MESSAGE_LEN);

    let name = match gate.request.viewer_name.as_str() {
        "" => gate.request.viewer_id.clone(),
        name => name.to_string(),
    };
    let takes_over = hello.handover && !hello.terminal_only;
    // What the profile of the password given does not allow, as for a first viewer.
    let profile_off = gate.profile_off.load(Ordering::Relaxed);
    let input = input && profile_off & switches::INPUT == 0;
    let audio = audio && profile_off & switches::AUDIO == 0;
    let Joined { id, mut frames, lost, handover } =
        shared.join(name, gate.request.viewer_id.clone(), takes_over, profile_off);
    gate.joined.store(true, Ordering::Relaxed);
    let mut handover = Some(handover);
    struct Leave<'a>(&'a Shared, u64);
    impl Drop for Leave<'_> {
        fn drop(&mut self) {
            self.0.leave(self.1);
        }
    }
    let _leave = Leave(&shared, id);
    struct PlainGuest(bool);
    impl Drop for PlainGuest {
        fn drop(&mut self) {
            if self.0 {
                crate::plain_guest(false);
            }
        }
    }
    let plain = shared.cursor_offered && !cursor;
    if plain {
        crate::plain_guest(true);
    }
    let _plain = PlainGuest(plain);
    info!(guests = shared.guests.lock().expect("guests").len(), "viewer joined the session");

    let display = shared.display.lock().expect("display").clone();
    ctrl_tx.send(&video_format(&display)).await?;
    // What the guest's session has: the keyboard and mouse, or nothing.
    let mut permissions = crate::permissions(0, 0);
    permissions.input = input;
    permissions.audio = audio;
    ctrl_tx.send(&control(Msg::Permissions(permissions))).await?;
    let mut video_tx = FramedSend::new(conn.open_uni().await?);

    // Answers to the viewer's pings, sent by the loop that owns the control channel.
    let (pong_tx, mut pong_rx) = mpsc::unbounded_channel::<Pong>();
    let mut pointer = crate::PointerSender::new(cursor_cache);
    let mut pointer_tick = tokio::time::interval(Duration::from_millis(16));
    pointer_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let video = async {
        loop {
            tokio::select! {
                _ = pointer_tick.tick(), if cursor => {
                    for msg in pointer.poll() {
                        ctrl_tx.send(&control(msg)).await?;
                    }
                }
                message = frames.recv() => match message {
                    Some(ToGuest::Frame(frame)) => {
                        if lost.load(Ordering::Relaxed) {
                            if !frame.keyframe {
                                continue;
                            }
                            lost.store(false, Ordering::Relaxed);
                        }
                        video_tx.send(&frame).await?;
                    }
                    Some(ToGuest::Format(display)) => ctrl_tx.send(&video_format(&display)).await?,
                    // The first viewer's session ended.
                    None => return anyhow::Ok(()),
                },
                Some(pong) = pong_rx.recv() => ctrl_tx.send(&control(Msg::Pong(pong))).await?,
                // The first viewer handed the session over to this one: the token
                // (the session ends right after, and it connects again with it).
                Ok(given) = async { handover.as_mut().expect("once").await }, if handover.is_some() => {
                    handover = None;
                    info!("session handed over to this guest");
                    ctrl_tx.send(&control(Msg::HandedOver(given))).await?;
                }
            }
        }
    };
    let input_loop = async {
        let mut rx = FramedRecv::with_limit(conn.accept_uni().await?, crate::HANDSHAKE_MESSAGE_LIMIT);
        while let Some(event) = rx.recv::<InputEvent>().await? {
            if input {
                shared.guest_input(id, event).await;
            }
        }
        anyhow::Ok(())
    };
    // The sound, while this guest's mute button is not pressed.
    let (audio_on_tx, mut audio_on_rx) = watch::channel(audio);
    let sound = async {
        if !audio {
            return std::future::pending().await;
        }
        struct Listening<'a>(&'a Shared, bool);
        impl Listening<'_> {
            fn set(&mut self, on: bool) {
                if on != self.1 {
                    self.0.listen(on);
                    self.1 = on;
                }
            }
        }
        impl Drop for Listening<'_> {
            fn drop(&mut self) {
                self.set(false);
            }
        }
        let mut listening = Listening(&shared, false);
        let mut packets = shared.audio.subscribe();
        loop {
            listening.set(*audio_on_rx.borrow_and_update());
            tokio::select! {
                changed = audio_on_rx.changed() => {
                    if changed.is_err() {
                        return anyhow::Ok(());
                    }
                }
                packet = packets.recv() => match packet {
                    Ok(packet) if listening.1 => match conn.send_datagram(packet.as_ref().clone().into()) {
                        Ok(()) => {}
                        Err(quinn::SendDatagramError::ConnectionLost(e)) => return Err(e.into()),
                        Err(e) => tracing::debug!("audio packet not sent to a guest: {e}"),
                    },
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return anyhow::Ok(()),
                },
            }
        }
    };
    let control_loop = async {
        while let Some(msg) = ctrl_rx.recv::<ControlMessage>().await? {
            match msg.msg {
                Some(Msg::Ping(ping)) => {
                    let _ =
                        pong_tx.send(Pong { ping_sent_us: ping.sent_us, agent_us: nuvira_proto::now_us() });
                }
                Some(Msg::RequestKeyframe(_)) => {
                    lost.store(true, Ordering::Relaxed);
                    shared.request_keyframe();
                }
                Some(Msg::SetAudio(set)) => {
                    let _ = audio_on_tx.send(set.on && audio);
                }
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    let result = tokio::select! {
        r = video => r,
        r = input_loop => r,
        r = control_loop => r,
        r = sound => r,
    };
    let result = crate::normal_end(result);
    if let Err(e) = &result {
        warn!("guest's session ended: {e:#}");
    }
    info!("viewer left the session");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a guest that can take the session over gets it, once, with its token.
    #[test]
    fn handover_goes_to_a_guest_that_can_take_it() {
        let (input, _input_rx) = mpsc::channel(1);
        let (events, _events_rx) = mpsc::unbounded_channel();
        let shared = Shared::new(Arc::new(AtomicBool::new(false)), display(), input, true, events, false, false);
        let web = shared.join("NuviraHub Web".into(), "111".into(), false, 0);
        let mut desk = shared.join("PC-B".into(), "222".into(), true, switches::FILES);
        let guests = shared.subscribe().borrow().clone();
        assert_eq!(guests.ids, [web.id, desk.id]);
        assert_eq!(guests.can_take_over, [false, true]);
        assert!(shared.hand_over(web.id, "PC-A", 0).is_none(), "a guest that cannot take it over");
        let (given, name) = shared.hand_over(desk.id, "PC-A", switches::AUDIO).expect("handed over");
        assert_eq!((given.profile_off, given.off), (switches::FILES, switches::AUDIO));
        let Handover { token, viewer_id, .. } = given;
        assert_eq!((viewer_id.as_str(), name.as_str()), ("222", "PC-B"));
        assert_eq!(token.len(), 24);
        let sent = desk.handover.try_recv().expect("token sent");
        assert_eq!((sent.token, sent.from), (token, "PC-A".to_string()));
        assert!(shared.hand_over(desk.id, "PC-A", 0).is_none(), "only once");
    }

    /// A guest that leaves lets go of what it held, also with the input's queue
    /// full, but not of what another guest holds too.
    #[tokio::test]
    async fn a_guest_that_leaves_releases_what_it_held() {
        use nuvira_proto::v1::input_event::Event;
        use nuvira_proto::v1::{Button, Key, MouseButton};
        let key = |code: &str, down| InputEvent { event: Some(Event::Key(Key { code: code.into(), down })) };
        let left = |down| {
            InputEvent { event: Some(Event::MouseButton(MouseButton { button: Button::Left as i32, down })) }
        };
        let (input, mut input_rx) = mpsc::channel(7);
        let (events, _events_rx) = mpsc::unbounded_channel();
        let shared = Shared::new(Arc::new(AtomicBool::new(false)), display(), input, true, events, false, false);
        let a = shared.join("A".into(), "1".into(), false, 0);
        let b = shared.join("B".into(), "2".into(), false, 0);
        for event in [key("KeyA", true), key("KeyA", false), key("ShiftLeft", true), left(true)] {
            shared.guest_input(a.id, event).await;
        }
        shared.guest_input(a.id, key("AltLeft", true)).await;
        shared.guest_input(b.id, key("AltLeft", true)).await;
        // Room for one release only: the other one waits.
        shared.leave(a.id);
        for _ in 0..6 {
            input_rx.recv().await.unwrap();
        }
        assert_eq!(input_rx.recv().await, Some(key("ShiftLeft", false)));
        assert_eq!(input_rx.recv().await, Some(left(false)));
        shared.leave(b.id);
        assert_eq!(input_rx.recv().await, Some(key("AltLeft", false)));
        assert!(input_rx.try_recv().is_err());
    }

    fn display() -> nuvira_capture::Display {
        nuvira_capture::Display {
            index: 0,
            name: "Screen".into(),
            left: 0,
            top: 0,
            width: 1280,
            height: 720,
            primary: true,
        }
    }

    fn frame(seq: u64, keyframe: bool) -> VideoFrame {
        VideoFrame { seq, keyframe, data: vec![0; 10], ..Default::default() }
    }

    /// A guest that does not read (a slow network): its queue fills up, the frames
    /// after are dropped, it is marked as waiting for a keyframe and one is asked
    /// for, at most every 2 s; the names go to the first viewer and to the app.
    #[test]
    fn slow_guest_waits_for_a_keyframe() {
        let keyframe = Arc::new(AtomicBool::new(false));
        let (input, _input_rx) = mpsc::channel(1);
        let (events, mut events_rx) = mpsc::unbounded_channel();
        let shared = Shared::new(keyframe.clone(), display(), input, true, events, true, false);
        let mut names = shared.subscribe();

        let Joined { id, frames: mut rx, lost, .. } = shared.join("NuviraHub Web".into(), "1".into(), false, 0);
        assert!(keyframe.swap(false, Ordering::Relaxed), "a keyframe for the new guest");
        assert!(lost.load(Ordering::Relaxed), "nothing shown before a keyframe");
        assert_eq!(names.borrow_and_update().names, ["NuviraHub Web"]);
        assert!(matches!(events_rx.try_recv(), Ok(AgentEvent::Guests { names }) if names == ["NuviraHub Web"]));

        // The guest's queue (8) fills up: the next frame is dropped and a keyframe
        // asked for, but not twice within 2 s.
        lost.store(false, Ordering::Relaxed);
        *shared.last_key.lock().unwrap() = None;
        for seq in 1..=8 {
            shared.frame(&frame(seq, false));
        }
        assert!(!lost.load(Ordering::Relaxed) && !keyframe.load(Ordering::Relaxed));
        shared.frame(&frame(9, false));
        assert!(lost.load(Ordering::Relaxed) && keyframe.swap(false, Ordering::Relaxed));
        shared.frame(&frame(10, false));
        assert!(!keyframe.load(Ordering::Relaxed), "a second keyframe within 2 s");
        // What it had queued it still gets; it shows nothing until the keyframe.
        let mut got = 0;
        while let Ok(ToGuest::Frame(_)) = rx.try_recv() {
            got += 1;
        }
        assert_eq!(got, 8);
        shared.frame(&frame(11, true));
        assert!(matches!(rx.try_recv(), Ok(ToGuest::Frame(f)) if f.keyframe));

        // The sound: guests that want it keep the capture going; the packets sent to
        // the first viewer reach them.
        let listeners = shared.listeners();
        shared.listen(true);
        shared.listen(true);
        shared.listen(false);
        assert_eq!(*listeners.borrow(), 1);
        let mut packets = shared.audio.subscribe();
        shared.audio_packet(&Arc::new(vec![0xA0, 1, 0, 0, 0, 9]));
        assert_eq!(packets.try_recv().unwrap().as_slice(), [0xA0, 1, 0, 0, 0, 9]);

        shared.leave(id);
        assert!(names.borrow_and_update().names.is_empty());
        // When the first viewer's session ends the guests' queues close.
        let Joined { frames: mut rx2, .. } = shared.join("PC-B".into(), "2".into(), false, 0);
        shared.end();
        assert!(rx2.try_recv().is_err() && rx2.is_closed());
    }
}
