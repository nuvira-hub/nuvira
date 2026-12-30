//! "Share my screen": the phone registered on the server, waiting for a
//! technician, while the person broadcasts the screen (iOS: the broadcast upload
//! extension). The same registration and routes as the desktop agent
//! (`nuvira-agent`, `signalling.rs`), without anything a phone cannot offer: no
//! clipboard, no files, no terminal, one viewer at a time. Keyboard and mouse only
//! on Android, while the app's accessibility service is on ([`Share::set_control`]):
//! the core hands them to the app, which turns them into touches.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::{Accept, Reject, client_message, server_message};
use nuvira_transport::identity::Identity;
use nuvira_transport::signal::{self, DeviceInfo, TransportMode};
use nuvira_transport::ways::{Avoid, Online, Ways};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::events::{Event, Sink};

/// Frames waiting to be sent: a slow network fills it, then frames are dropped
/// until the next keyframe.
pub const FRAME_QUEUE_LEN: usize = 3;
/// Viewers connecting (password not given yet) at the same time.
const MAX_ATTEMPTS: u32 = 4;
/// Wrong passwords before the share stops taking connections (the person starts
/// sharing again, with a new password).
pub const MAX_WRONG: u32 = 10;
/// Pause between two registrations that failed.
const RETRY: Duration = Duration::from_secs(5);
/// The ID last registered, next to the device key: shown at once by the app.
pub const ID_FILE: &str = "device_id.txt";
/// The device key in the data folder (the App Group container on iOS).
pub const KEY_FILE: &str = "device.key";

/// One encoded picture of the screen, in Annex B.
pub struct Frame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub capture_us: u64,
    pub encode_us: u32,
}

/// The share and what the session in progress needs from it.
pub struct Share {
    sink: Mutex<Option<Sink>>,
    pub(crate) password: String,
    pub(crate) device_name: String,
    /// The phone can take keyboard and mouse at all (Android): `Hello.text`.
    pub(crate) input: bool,
    /// The technician may control the phone now (the accessibility service is on).
    pub(crate) control: watch::Sender<bool>,
    /// Where frames go while a viewer is admitted.
    pub(crate) frames: Mutex<Option<mpsc::Sender<Frame>>>,
    need_keyframe: AtomicBool,
    pub(crate) chat: Mutex<Option<mpsc::UnboundedSender<String>>>,
    /// A viewer is admitted (password right).
    pub(crate) busy: AtomicBool,
    /// Viewers connected that have not given the password yet.
    pub(crate) attempts: AtomicU32,
    pub(crate) wrong: AtomicU32,
    /// Increased to end the session in progress (the person at the phone).
    pub(crate) end: watch::Sender<u64>,
    /// True once the share stops.
    pub(crate) stop: watch::Sender<bool>,
}

impl Share {
    /// `input`: the phone can be controlled (Android), once [`Share::set_control`] says so.
    pub fn new(sink: Sink, password: String, device_name: String, input: bool) -> Arc<Self> {
        Arc::new(Share {
            sink: Mutex::new(Some(sink)),
            password,
            device_name,
            input,
            control: watch::channel(false).0,
            frames: Mutex::new(None),
            need_keyframe: AtomicBool::new(true),
            chat: Mutex::new(None),
            busy: AtomicBool::new(false),
            attempts: AtomicU32::new(0),
            wrong: AtomicU32::new(0),
            end: watch::channel(0).0,
            stop: watch::channel(false).0,
        })
    }

    /// Tells the Swift side, unless the share was closed. The lock is held during
    /// the callback, so [`Share::close`] returns only when none is running.
    pub fn emit(&self, event: Event) {
        if let Some(sink) = self.sink.lock().expect("sink").as_ref() {
            sink.send(event);
        }
    }

    /// No more events after this returns.
    pub fn close(&self) {
        self.sink.lock().expect("sink").take();
    }

    /// Whether frames are wanted now (a viewer is admitted): the extension can
    /// skip the conversion meanwhile.
    pub fn wants_frames(&self) -> bool {
        self.frames.lock().expect("frames").is_some()
    }

    /// A frame from the encoder. Dropped without a viewer, and after a dropped one
    /// until the next keyframe (asked for at once).
    pub fn push(&self, frame: Frame) {
        let frames = self.frames.lock().expect("frames");
        let Some(tx) = frames.as_ref() else { return };
        let keyframe = frame.keyframe;
        if !keyframe && self.need_keyframe.load(Ordering::Relaxed) {
            return;
        }
        match tx.try_send(frame) {
            Ok(()) if keyframe => self.need_keyframe.store(false, Ordering::Relaxed),
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.need_keyframe.swap(true, Ordering::Relaxed) {
                    drop(frames);
                    self.emit(Event::Keyframe);
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// A keyframe as the next frame (the viewer asked, or a frame was lost).
    pub fn ask_keyframe(&self) {
        self.need_keyframe.store(true, Ordering::Relaxed);
        self.emit(Event::Keyframe);
    }

    /// From now on frames go to `tx`, starting with a keyframe.
    pub(crate) fn start_frames(&self, tx: mpsc::Sender<Frame>) {
        *self.frames.lock().expect("frames") = Some(tx);
        self.ask_keyframe();
    }

    pub(crate) fn stop_frames(&self) {
        self.frames.lock().expect("frames").take();
    }

    /// No more connections: too many wrong passwords.
    pub(crate) fn locked(&self) -> bool {
        self.wrong.load(Ordering::Relaxed) >= MAX_WRONG
    }

    /// The person at the phone ends the session in progress (sharing goes on).
    pub fn end_session(&self) {
        self.end.send_modify(|n| *n += 1);
    }

    /// Whether the technician may control the phone (the accessibility service is
    /// on): told to the viewer at once, also during a session.
    pub fn set_control(&self, on: bool) {
        let on = self.input && on;
        // Only a change goes to the viewer (Android may say the same twice).
        self.control.send_if_modified(|now| std::mem::replace(now, on) != on);
    }

    pub fn send_chat(&self, text: String) {
        if let Some(chat) = self.chat.lock().expect("chat").as_ref() {
            let _ = chat.send(text);
        }
    }
}

/// Registers on `server_name` and serves viewers until the share stops.
pub async fn run(share: Arc<Share>, server_name: String) {
    let mut stop = share.stop.subscribe();
    tokio::select! {
        () = serve(&share, &server_name) => {}
        _ = stop.wait_for(|s| *s) => info!("sharing stopped"),
    }
}

async fn serve(share: &Arc<Share>, server_name: &str) {
    let server_name = signal::server_or_public(server_name).to_string();
    let identity = loop {
        let path = nuvira_transport::identity::data_dir().join(KEY_FILE);
        match tokio::task::spawn_blocking(move || Identity::load_or_create(&path)).await {
            Ok(Ok(identity)) => break Arc::new(identity),
            Ok(Err(e)) => share.emit(Event::Offline { reason: format!("device key: {e:#}") }),
            Err(e) => share.emit(Event::Offline { reason: format!("device key: {e}") }),
        }
        tokio::time::sleep(RETRY).await;
    };
    // How this network treats the connection (docs/59-blocked-networks.md).
    let mut ways = Ways::default();
    loop {
        let mut online = None;
        let mut wait = RETRY;
        if let Err(e) = signal_loop(share, &server_name, &identity, &mut ways, &mut online).await {
            let next = ways.after(online, &e);
            wait = next.wait;
            warn!("connection with nuvira-server lost: {e:#}; retrying in {} s", wait.as_secs());
            let reason = match next.blocked {
                true => nuvira_transport::ways::BLOCKED.to_string(),
                // The server had answered: nothing to check in the settings, and the
                // next attempt starts by itself. Not a message key: only "not
                // reached yet" is shown.
                false if signal::is_unreachable(&e) && online.is_some() || e.is::<signal::CutOff>() => {
                    format!("{e:#}")
                }
                false => crate::server::reason(&e, crate::server::FAILED),
            };
            share.emit(Event::Offline { reason });
        }
        tokio::time::sleep(wait).await;
    }
}

/// The server's address, resolved off the runtime's threads.
pub(crate) async fn resolve(server_name: &str) -> Result<std::net::SocketAddr> {
    let name = server_name.to_string();
    tokio::task::spawn_blocking(move || nuvira_transport::resolve_addr(&name, signal::DEFAULT_PORT)).await?
}

/// Registers the device (`reachable`: it receives connection requests).
pub(crate) async fn register(
    server_name: &str,
    identity: &Identity,
    device_name: &str,
    reachable: bool,
    avoid: Avoid,
) -> Result<signal::Signal> {
    let server = resolve(server_name).await?;
    let expected = signal::known_server::get(server_name);
    let ws_url = nuvira_transport::ws::default_url(server_name, server);
    let device = DeviceInfo { name: device_name, reachable, alias: None };
    let signal =
        signal::connect_avoiding(server, &ws_url, TransportMode::Auto, avoid, expected, identity, &device)
            .await?;
    if expected.is_none() {
        signal::known_server::remember(server_name, &signal.server_fingerprint)?;
    }
    let dir = nuvira_transport::identity::data_dir();
    if let Err(e) = std::fs::write(dir.join(ID_FILE), &signal.device_id) {
        warn!("ID not kept: {e}");
    }
    Ok(signal)
}

async fn signal_loop(
    share: &Arc<Share>,
    server_name: &str,
    identity: &Arc<Identity>,
    ways: &mut Ways,
    online: &mut Option<Online>,
) -> Result<()> {
    let mut signal = register(server_name, identity, &share.device_name, true, ways.avoid()).await?;
    *online = Some(ways.registered(&signal.transport));
    let id = signal.device_id.clone();
    info!("registered on {server_name}: ID {id}");
    // On a network that cuts the connections "ready" waits until this one holds.
    let mut announced = false;
    let proved = tokio::time::sleep(ways.hold());
    tokio::pin!(proved);
    if ways.hold().is_zero() {
        share.emit(Event::Online { id: id.clone() });
        announced = true;
    }
    let relay_alt = match signal.transport {
        nuvira_transport::ServerTransport::Udp => {
            nuvira_transport::other_family(server_name, signal.server).await
        }
        nuvira_transport::ServerTransport::WebSocket(_) => None,
    };
    let mut accepted: HashSet<String> = HashSet::new();
    loop {
        let msg = tokio::select! {
            () = &mut proved, if !announced => {
                share.emit(Event::Online { id: id.clone() });
                announced = true;
                continue;
            }
            msg = signal.rx.recv() => msg?,
        };
        let reply = match msg {
            Some(server_message::Msg::Incoming(inc)) => {
                // A technician got here: it works. Said before the session starts,
                // whose own status comes after it.
                if !std::mem::replace(&mut announced, true) {
                    share.emit(Event::Online { id: id.clone() });
                }
                info!("connection request from {} ({})", inc.viewer_name, inc.viewer_id);
                let refuse = share.busy.load(Ordering::Relaxed)
                    || share.attempts.load(Ordering::Relaxed) >= MAX_ATTEMPTS
                    || share.locked();
                if refuse {
                    Some(client_message::Msg::Reject(Reject {
                        session_id: inc.session_id,
                        reason: "@agent.busy".into(),
                    }))
                } else {
                    accepted.insert(inc.session_id.clone());
                    Some(client_message::Msg::Accept(Accept { session_id: inc.session_id }))
                }
            }
            Some(server_message::Msg::Route(route)) => {
                if !accepted.remove(&route.session_id) {
                    warn!("route of a session not accepted here: ignored");
                    continue;
                }
                let route = nuvira_transport::p2p::Route {
                    relay: signal.server,
                    transport: signal.transport.clone(),
                    token: route.relay_token.as_slice().try_into().context("invalid relay token")?,
                    peer_public_key: route
                        .peer_public_key
                        .as_slice()
                        .try_into()
                        .context("invalid viewer key")?,
                    role: nuvira_transport::p2p::Role::Agent,
                    relay_alt,
                };
                share.attempts.fetch_add(1, Ordering::Relaxed);
                let (share, identity) = (share.clone(), identity.clone());
                tokio::spawn(async move {
                    if let Err(e) = crate::session::relayed(&share, &identity, &route).await {
                        info!("session: {e:#}");
                    }
                });
                None
            }
            Some(server_message::Msg::Error(e)) => {
                warn!("nuvira-server: {}", e.message);
                None
            }
            Some(_) => None,
            None => bail!("nuvira-server closed the connection"),
        };
        if let Some(reply) = reply {
            signal.tx.send(reply).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(keyframe: bool) -> Frame {
        Frame { data: vec![1], keyframe, width: 10, height: 20, capture_us: 0, encode_us: 0 }
    }

    #[test]
    fn frames_without_a_viewer_are_dropped() {
        let share = Share::new(Sink::none(), "pw".into(), "phone".into(), false);
        assert!(!share.wants_frames());
        share.push(frame(true));
    }

    #[test]
    fn a_full_queue_waits_for_the_next_keyframe() {
        let share = Share::new(Sink::none(), "pw".into(), "phone".into(), false);
        let (tx, mut rx) = mpsc::channel(FRAME_QUEUE_LEN);
        share.start_frames(tx);
        // The first frame must be a keyframe.
        share.push(frame(false));
        assert!(rx.try_recv().is_err());
        share.push(frame(true));
        assert!(rx.try_recv().unwrap().keyframe);
        // The queue fills up: the frame after is lost, then only a keyframe goes in.
        for _ in 0..FRAME_QUEUE_LEN + 1 {
            share.push(frame(false));
        }
        for _ in 0..FRAME_QUEUE_LEN {
            assert!(!rx.try_recv().unwrap().keyframe);
        }
        share.push(frame(false));
        assert!(rx.try_recv().is_err());
        share.push(frame(true));
        assert!(rx.try_recv().unwrap().keyframe);
        share.push(frame(false));
        assert!(!rx.try_recv().unwrap().keyframe);
        share.stop_frames();
        assert!(!share.wants_frames());
    }
}
