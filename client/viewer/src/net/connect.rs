//! From the start of a session to its channels: the connection to the agent (direct or
//! through nuvira-server), the handshake (password, confirmation, two-factor code) and
//! how the connection is closed.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::{ControlMessage, Hello, InputEvent, control_message::Msg};
use nuvira_transport::{FramedRecv, FramedSend};
use tokio::sync::mpsc;
use tracing::info;
use winit::event_loop::EventLoopProxy;

use super::{Denied, NetEvent, Target, control, remote_is_windows};

/// How the connection goes and the server's session id, for the statistics log.
pub(super) struct PathInfo {
    /// `direct`, `relay` or `websocket`.
    pub(super) path: &'static str,
    pub(super) session_id: Option<String>,
    /// The server has saved credentials (S6): how to ask it for them.
    pub(super) credentials: Option<crate::credentials::Access>,
    /// Reached on the local network without the server (`path` is `lan`): where.
    pub(super) lan: Option<LanPeer>,
    /// The places the computer was announced at while it was reached there: the
    /// agent announces only its usual port ([`LanMemory::remember`]).
    pub(super) lan_announced: Vec<LanPeer>,
    /// The agent's device key (the server's word, or the one proven on the local
    /// network): a reconnection with a token proves the token there only to this
    /// key ([`LanResume`]).
    pub(super) agent_key: Option<[u8; 32]>,
}

/// Where a computer was reached on the local network without the server: its
/// listener's addresses and its device key, as announced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LanPeer {
    addrs: Vec<SocketAddr>,
    key: [u8; 32],
}

/// The computer of a session window was last reached on the local network
/// without the server ([`LanPeer`]): its reconnections (a sign-in or a sign-out
/// there, the agent started again, a restart) try that first instead of after
/// the server, and come back in a moment. The last [`LAN_REMEMBERED`] places of
/// the same agent key are kept, newest first, and all dialed at once: a viewer
/// that reached the next agent on its temporary port (the agent before still
/// held the usual one) dialed only that dead port at the next sign-in and found
/// the usual one by search 2.4 s later (LAB 2026-12-18). Shared by the clones
/// of a [`Target`], so it lasts as long as the window.
#[derive(Clone, Default)]
pub struct LanMemory(Arc<Mutex<Vec<LanPeer>>>, Arc<Mutex<Option<std::time::Instant>>>, Arc<Mutex<LanResume>>);

/// What a window's reconnection with a token may do on the local network
/// (review of 2026-12-18, findings 1 and 2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LanResume {
    /// The device key of the agent of the session opened last (the one lost):
    /// the token's secret is proven only to it, and without a password only it
    /// is dialed. A device announcing the computer's ID with another key (an
    /// impostor) is not trusted on the token's account.
    agent_key: Option<[u8; 32]>,
    /// While reconnecting with a token, the password was refused on the local
    /// network ("nothing matched"): it is not tried there again until a
    /// connection opens, only the token (no wrong password to the agent). Each
    /// wrong one counts there: 5 locked the window's key, 20 in 10 minutes the
    /// computer to new viewers.
    password_refused: bool,
}

/// Places of the computer on the local network a window remembers.
const LAN_REMEMBERED: usize = 3;

impl LanMemory {
    pub(crate) fn remembered(&self) -> bool {
        !self.0.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// The window waits to connect again by itself since `since` (an agent that
    /// left for the next one, a restart, a lost connection): see
    /// [`LanMemory::rejoining_lately`].
    pub(crate) fn rejoining(&self, since: Option<std::time::Instant>) {
        *self.1.lock().unwrap_or_else(|e| e.into_inner()) = since;
    }

    /// The window started waiting to connect again less than
    /// [`LAN_BRIEF_WHILE_REJOINING`] ago: its attempts follow one another
    /// quickly, and the server is asked again sooner than a search on the local
    /// network takes ([`open_connection`]).
    fn rejoining_lately(&self) -> bool {
        self.1
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|since| since.elapsed() < LAN_BRIEF_WHILE_REJOINING)
    }

    /// No connection, but the computer answered "not now" at `places` on the
    /// local network ([`LanTry::answered_for_now`]): kept when none is
    /// remembered, for the next attempt to dial there first.
    fn answered_for_now(&self, places: &[LanPeer]) {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_empty() && !places.is_empty() {
            let addrs: Vec<&Vec<SocketAddr>> = places.iter().map(|p| &p.addrs).collect();
            info!(?addrs, "the computer answered on the local network: the next attempts start there");
            *held = places.iter().take(LAN_REMEMBERED).cloned().collect();
        }
    }

    fn get(&self) -> Vec<LanPeer> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A connection was opened: `reached` where on the local network (`None`:
    /// through the server, the places are forgotten), `announced` the places the
    /// computer was announced at meanwhile.
    fn remember(&self, reached: Option<&LanPeer>, announced: &[LanPeer], agent_key: Option<[u8; 32]>) {
        *self.2.lock().unwrap_or_else(|e| e.into_inner()) = LanResume { agent_key, password_refused: false };
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let places = remembered_places(&held, reached, announced);
        if *held != places {
            match places.is_empty() {
                false => {
                    let addrs: Vec<&Vec<SocketAddr>> = places.iter().map(|p| &p.addrs).collect();
                    info!(?addrs, "reconnections try the local network first");
                }
                true => info!("reconnections go through the server first again"),
            }
            *held = places;
        }
    }
}

/// The places [`LanMemory`] keeps after a connection: the one `reached` first;
/// then, when it was not announced (an agent listens on a temporary port while
/// the one before still holds the usual one, and announces only the usual one),
/// the places of the same key announced (the usual port); then the places held
/// before with the same key. Each place once, at most [`LAN_REMEMBERED`].
fn remembered_places(held: &[LanPeer], reached: Option<&LanPeer>, announced: &[LanPeer]) -> Vec<LanPeer> {
    let Some(reached) = reached else { return Vec::new() };
    let mut places = vec![reached.clone()];
    let usual: &[LanPeer] = match announced.iter().any(|a| a.same_place(reached)) {
        true => &[],
        false => announced,
    };
    for peer in usual.iter().chain(held) {
        if peer.key != reached.key {
            continue;
        }
        match places.iter_mut().find(|p| p.same_place(peer)) {
            Some(place) => place.add_addrs(peer),
            None => places.push(peer.clone()),
        }
    }
    places.truncate(LAN_REMEMBERED);
    places
}

/// Connection to the agent: direct, or asking nuvira-server for the route.
/// Also returns whether the path is direct (`false`: through the server's relay).
pub(super) async fn open_connection(
    target: Target,
    password: Option<&str>,
) -> Result<(nuvira_transport::Connection, bool, Option<crate::upload::Target>, PathInfo)> {
    use nuvira_proto::v1::{Connect, Role, client_message, server_message};
    use nuvira_transport::{identity::Identity, p2p, signal};
    match target {
        Target::Direct { addr, fingerprint } => {
            let info = PathInfo {
                path: "direct",
                session_id: None,
                credentials: None,
                lan: None,
                lan_announced: Vec::new(),
                agent_key: None,
            };
            Ok((nuvira_transport::connect(addr, fingerprint).await?, true, None, info))
        }
        Target::Server {
            server,
            server_name,
            server_key,
            transport,
            server_ws,
            device_id,
            identity,
            lan: memory,
        } => {
            let identity_path = identity.clone();
            // On a blocking thread: it may wait up to 20 s for a locked keyring
            // (review NET-14).
            let identity = tokio::task::spawn_blocking(move || {
                Identity::load_or_create_within(&identity, Some(std::time::Duration::from_secs(20)))
            })
            .await?
            .map_err(|e| {
                match e.downcast_ref::<nuvira_transport::identity::KeyringLocked>() {
                    Some(locked) => {
                        tracing::warn!("{locked}");
                        // The Keychain on macOS; KWallet or GNOME Keyring on Linux.
                        let key = if cfg!(target_os = "macos") {
                            "viewer.keyring_locked_mac"
                        } else {
                            "viewer.keyring_locked"
                        };
                        anyhow::anyhow!(nuvira_i18n::t(key))
                    }
                    None => e,
                }
            })?;
            let identity = Arc::new(identity);
            let expected = server_key.or_else(|| signal::known_server::get(&server_name));
            let reconnecting = password.is_some_and(|p| p.starts_with(crate::RESUME_TOKEN));
            // The computer may also be announced on the local network: reached there
            // directly when the server does not answer (docs/49-lan-discovery.md),
            // or first when this window last reached it there.
            let mut lan = LanTry::start(
                expected.as_ref(),
                &device_id,
                password,
                &identity_path,
                memory.get(),
                memory.2.clone(),
            );
            // The server answered this attempt ([`LAN_SERVER_GRACE`]).
            let server_reached = std::sync::atomic::AtomicBool::new(false);
            let via_server = async {
                let name = nuvira_transport::device_name();
                // The viewer receives no connections: several session windows can coexist.
                let device = signal::DeviceInfo { name: &name, reachable: false, alias: None };
                let ws_url =
                    server_ws.unwrap_or_else(|| nuvira_transport::ws::default_url(&server_name, server));
                let mut sig =
                    signal::connect_auto(server, &ws_url, transport, expected, &identity, &device).await?;
                server_reached.store(true, std::sync::atomic::Ordering::Relaxed);
                // The WebSocket that answered (the server's port or 443), for the
                // connections that follow this one.
                let ws_url = match &sig.transport {
                    nuvira_transport::ServerTransport::WebSocket(url) => {
                        info!("connected to nuvira-server through the WebSocket {url}");
                        url.clone()
                    }
                    nuvira_transport::ServerTransport::Udp => ws_url,
                };
                if expected.is_none() {
                    signal::known_server::remember(&server_name, &sig.server_fingerprint)?;
                }
                info!(id = sig.device_id, "registered on {server_name}; requesting {device_id}");
                keep_own_id(&identity_path, &sig.server_fingerprint, &sig.device_id);
                // The app's address book sign-in, for the session log (who worked on it).
                let account_token = std::env::var("NUVIRA_ACCOUNT_TOKEN").unwrap_or_default();
                sig.tx
                    .send(client_message::Msg::Connect(Connect {
                        device_id: device_id.clone(),
                        account_token: account_token.clone(),
                    }))
                    .await?;
                let wait_route = async {
                    loop {
                        match sig.rx.recv().await? {
                            Some(server_message::Msg::Route(r)) if r.role() == Role::Viewer => {
                                break anyhow::Ok(r);
                            }
                            // Refused by the server's lists of who may connect (NuviraHub
                            // Pro): a decision, as the computer's own refusal, said the
                            // same way and not tried again ([`server_decided`]).
                            Some(server_message::Msg::Error(e)) if e.message == NOT_ALLOWED => {
                                return Err(Denied(e.message).into());
                            }
                            Some(server_message::Msg::Error(e)) => {
                                bail!("{}", nuvira_i18n::message(&e.message))
                            }
                            Some(_) => {}
                            None => bail!("nuvira-server closed the connection"),
                        }
                    }
                };
                // Reconnecting after a network loss: the server may still hold the
                // agent's old connection (dead with the network) and hand it the
                // request, which nobody answers (a server answers that only after
                // 60 s): asked again instead. A live agent answers in a moment.
                let route =
                    match reconnecting {
                        true => tokio::time::timeout(RECONNECT_ROUTE_WAIT, wait_route).await.unwrap_or_else(
                            |_| Err(anyhow::anyhow!("{}", nuvira_i18n::message("@agent.device_no_answer"))),
                        )?,
                        false => wait_route.await?,
                    };
                let session_id = route.session_id.clone();
                let peer_id = route.peer_id.clone();
                let route = p2p::Route {
                    relay: server,
                    transport: sig.transport.clone(),
                    token: route.relay_token.as_slice().try_into().context("invalid relay token")?,
                    peer_public_key: route
                        .peer_public_key
                        .as_slice()
                        .try_into()
                        .context("invalid agent key")?,
                    role: p2p::Role::Viewer,
                    relay_alt: match sig.transport {
                        nuvira_transport::ServerTransport::Udp => {
                            nuvira_transport::other_family(&server_name, server).await
                        }
                        nuvira_transport::ServerTransport::WebSocket(_) => None,
                    },
                };
                // NuviraHub Pro: the recordings of this session go to the server too.
                let upload =
                    sig.features.iter().any(|f| f == "pro.recording").then(|| crate::upload::Target {
                        server: server_name.clone(),
                        server_key: nuvira_transport::fingerprint_hex(&sig.server_fingerprint),
                        transport,
                        server_ws: Some(ws_url.clone()),
                        identity: identity_path.clone(),
                        session: session_id.clone(),
                    });
                // NuviraHub Pro: saved credentials, asked for with the same account
                // and key on an API connection of their own to this server.
                let credentials =
                    crate::credentials::Access::for_server(&sig.features, &account_token, |token| {
                        crate::credentials::Access {
                            server_name: server_name.clone(),
                            server,
                            ws_url: ws_url.clone(),
                            transport: match sig.transport {
                                nuvira_transport::ServerTransport::WebSocket(_) => {
                                    nuvira_transport::signal::TransportMode::WebSocket
                                }
                                nuvira_transport::ServerTransport::Udp => {
                                    nuvira_transport::signal::TransportMode::Udp
                                }
                            },
                            fingerprint: sig.server_fingerprint,
                            identity: identity_path.clone(),
                            token,
                            session_id: session_id.clone(),
                            device_id: Some(peer_id.clone())
                                .filter(|p| !p.is_empty())
                                .unwrap_or_else(|| device_id.clone()),
                        }
                    });
                let (conn, path) = p2p::viewer_connect(&identity, &route).await?;
                let remote = p2p::canonical(conn.remote_address());
                let family = if remote.is_ipv6() { "IPv6" } else { "IPv4" };
                info!(?path, %remote, family, "path");
                let info = PathInfo {
                    path: match (path == p2p::Path::Direct, &route.transport) {
                        (true, _) => "direct",
                        (false, nuvira_transport::ServerTransport::WebSocket(_)) => "websocket",
                        (false, nuvira_transport::ServerTransport::Udp) => "relay",
                    },
                    session_id: Some(session_id),
                    credentials,
                    lan: None,
                    lan_announced: Vec::new(),
                    agent_key: Some(route.peer_public_key),
                };
                anyhow::Ok((conn, path == p2p::Path::Direct, upload, info))
            };
            tokio::pin!(via_server);
            let opened = if lan.first() {
                // Last reached on the local network: there at once, the server at the
                // same time; the first to connect is used, the other one dropped (a
                // connection without a session yet, closed at once).
                let fast = lan.fast(identity.clone(), |wait| async move {
                    nuvira_discovery::scan_all(wait).await.unwrap_or_default()
                });
                tokio::pin!(fast);
                tokio::select! {
                    r = &mut via_server => match r {
                        Ok(done) => Ok(done),
                        Err(e) => fast.await.map_err(|l| lan.worse(l, e)),
                    },
                    r = &mut fast => match r {
                        Ok(done) => Ok(done),
                        // Neither the password nor the token: the server is not asked.
                        Err(l) if lan.ends_it(&l) => Err(l),
                        Err(l) => {
                            info!("not on the local network as before ({l:#}): through the server");
                            // A server not reached yet is given a moment more, not
                            // its whole timeout: the window tries again 1 s later,
                            // the local network first. Waiting for an unreachable
                            // server (UDP 3 s, a new socket 1 s, then the
                            // WebSocket) made the attempts there come every 5-6 s
                            // instead (PC-RTX 2026-12-18: up to 5 s after the
                            // network came back). One reached is waited for.
                            // A refusal there (a Denied) is left to the server's
                            // answer as before (`LanTry::worse`).
                            let reached = || server_reached.load(std::sync::atomic::Ordering::Relaxed);
                            match reached() || l.downcast_ref::<Denied>().is_some() {
                                true => via_server.await.map_err(|e| lan.worse(l, e)),
                                false => match tokio::time::timeout(LAN_SERVER_GRACE, &mut via_server).await {
                                    Ok(r) => r.map_err(|e| lan.worse(l, e)),
                                    Err(_) if reached() => via_server.await.map_err(|e| lan.worse(l, e)),
                                    Err(_) => {
                                        info!("the server has not answered either: the next attempt starts on the local network");
                                        Err(l)
                                    }
                                },
                            }
                        }
                    },
                }
            } else {
                let early = tokio::select! {
                    r = &mut via_server => Some(r),
                    () = tokio::time::sleep(LAN_AFTER) => None,
                };
                match early {
                    Some(Ok(done)) => Ok(done),
                    // The window is waiting for the computer and asks the server again
                    // in a moment (an agent that left for the next one): a search on
                    // the local network would hold that back by up to 2.5 s, and a
                    // place that does not answer by 5 s more (8.5 s between two
                    // requests at a boot, Lenovo W11 2026-12-18). Only a search
                    // already over is used.
                    // The server's lists refused this viewer: the computer on the
                    // local network would refuse it too (it keeps the IDs of those
                    // lists), only with a vaguer reason.
                    Some(Err(e)) if server_decided(&e) => Err(e),
                    Some(Err(e)) if memory.rejoining_lately() => {
                        match tokio::time::timeout(LAN_GRACE_WHILE_REJOINING, lan.connect(&identity, None))
                            .await
                        {
                            Ok(Some(r)) => r.map_err(|l| if lan.resuming { e } else { l }),
                            Ok(None) | Err(_) => Err(e),
                        }
                    }
                    // The server failed: the local network, if the computer is there;
                    // the places found are given little time (a live agent answers in
                    // a moment there), the server is asked again after it.
                    Some(Err(e)) => match lan.connect(&identity, Some(LAN_DIAL_AFTER_SERVER)).await {
                        Some(r) => r.map_err(|l| shown_after_server_failed(lan.resuming, e, l)),
                        None => Err(e),
                    },
                    // No answer from the server yet: the local network if the computer
                    // is there, otherwise the server is waited for.
                    None => match lan.connect(&identity, None).await {
                        Some(Ok(done)) => Ok(done),
                        Some(Err(l)) if !lan.resuming && lan_answered(&l) => Err(l),
                        // Announced there but its place did not answer (a firewall on
                        // the computer, a record of an agent gone): the server, still
                        // on its way, is waited for. Ending here closed sessions whose
                        // relay needed more than 5 s (the WebSocket fallback, Lenovo
                        // W11 behind ESET, 2026-12-21).
                        Some(Err(l)) if !lan.resuming => {
                            info!("not reached on the local network ({l:#}): through the server");
                            via_server.await.map_err(|e| lan.worse(l, e))
                        }
                        // With a token the computer does not take on the local network
                        // (a session through the server): the server still decides.
                        Some(Err(_)) | None => via_server.await,
                    },
                }
            };
            // Remembered for this window's next reconnection.
            match &opened {
                Ok((_, _, _, info)) => {
                    memory.remember(info.lan.as_ref(), &info.lan_announced, info.agent_key)
                }
                Err(_) => memory.answered_for_now(&lan.answered_for_now),
            }
            opened
        }
    }
}

/// Reconnecting to a computer last reached on the local network: once
/// [`LanTry::fast`] gave up, how much longer a server not reached yet is waited
/// for (it had the same [`LAN_FIRST_WAIT`] already; its WebSocket starts after
/// about 4 s).
const LAN_SERVER_GRACE: Duration = Duration::from_millis(2000);

/// Reconnecting after a network loss: how long the route is waited for before
/// asking again (see `open_connection`).
const RECONNECT_ROUTE_WAIT: Duration = Duration::from_secs(10);

/// Without an answer from the server within this time, a computer announced on
/// the local network is reached directly.
const LAN_AFTER: Duration = Duration::from_secs(5);

/// A window waiting to connect again: for this long after it started waiting,
/// an attempt the server refused uses the local network only if it answers
/// within [`LAN_GRACE_WHILE_REJOINING`] (`open_connection`); later the whole
/// search again, in case only the local network reaches the computer.
const LAN_BRIEF_WHILE_REJOINING: Duration = Duration::from_secs(12);
const LAN_GRACE_WHILE_REJOINING: Duration = Duration::from_millis(300);

/// The server refused: how long the places found on the local network are given
/// to answer (a live agent there answers in milliseconds; QUIC repeats a lost
/// first packet after ~1 s).
const LAN_DIAL_AFTER_SERVER: Duration = Duration::from_millis(2500);

type Opened = (nuvira_transport::Connection, bool, Option<crate::upload::Target>, PathInfo);

/// This viewer's own ID on a server, kept next to its key: on the local network it
/// introduces itself with it (the computer believes it only if the server once
/// vouched for this key).
fn own_id_path(identity: &std::path::Path) -> std::path::PathBuf {
    identity.with_extension("lan-id")
}

fn keep_own_id(identity: &std::path::Path, fingerprint: &[u8], id: &str) {
    let text = format!("{} {id}\n", nuvira_discovery::server_tag(fingerprint));
    if std::fs::read_to_string(own_id_path(identity)).ok().as_deref() != Some(text.as_str()) {
        let _ = std::fs::write(own_id_path(identity), text);
    }
}

fn own_id(identity: &std::path::Path, tag: &str) -> String {
    let text = std::fs::read_to_string(own_id_path(identity)).unwrap_or_default();
    let mut parts = text.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(t), Some(id)) if t == tag => id.to_string(),
        _ => String::new(),
    }
}

/// This viewer's own ID on `server_name`: the ID a computer's list and the console's
/// list of who may connect name it by, not the "Your ID" of the app's own computer
/// (A1, docs/42-access-rules.md). Kept from the last session there; otherwise the
/// viewer's key registers once to learn it, as a session would.
pub async fn technician_id(server_name: &str, server_key: Option<&str>) -> Result<String> {
    technician_id_of(&nuvira_transport::identity::data_dir().join("viewer.key"), server_name, server_key)
        .await
}

async fn technician_id_of(
    identity_path: &std::path::Path,
    server_name: &str,
    server_key: Option<&str>,
) -> Result<String> {
    use nuvira_transport::signal;
    let server_name = signal::server_or_public(server_name).to_string();
    let identity_path = identity_path.to_path_buf();
    let server_key = server_key.map(nuvira_transport::parse_fingerprint).transpose()?;
    let expected = server_key.or_else(|| signal::known_server::get(&server_name));
    if let Some(fingerprint) = &expected {
        let kept = own_id(&identity_path, &nuvira_discovery::server_tag(fingerprint));
        if !kept.is_empty() {
            return Ok(kept);
        }
    }
    let path = identity_path.clone();
    let identity = tokio::task::spawn_blocking(move || {
        nuvira_transport::identity::Identity::load_or_create_within(&path, Some(Duration::from_secs(20)))
    })
    .await??;
    let server = nuvira_transport::resolve_addr(&server_name, signal::DEFAULT_PORT)?;
    let name = nuvira_transport::device_name();
    let device = signal::DeviceInfo { name: &name, reachable: false, alias: None };
    let ws_url = nuvira_transport::ws::default_url(&server_name, server);
    let sig =
        signal::connect_auto(server, &ws_url, signal::TransportMode::Auto, expected, &identity, &device)
            .await?;
    if expected.is_none() {
        signal::known_server::remember(&server_name, &sig.server_fingerprint)?;
    }
    keep_own_id(&identity_path, &sig.server_fingerprint, &sig.device_id);
    Ok(sig.device_id.clone())
}

/// What the viewer proves and says on the local network: its password and its
/// ID, and the secret of its reconnection token when it has one
/// (`LanSecret.resume`).
struct LanCredentials {
    password: String,
    own_id: String,
    resume: Option<Vec<u8>>,
    /// The only device key `resume` is proven to ([`LanResume::agent_key`]).
    resume_key: Option<[u8; 32]>,
}

impl LanCredentials {
    /// The secret of the token for the computer at `peer`: only for the key of
    /// the session lost.
    fn resume_for(&self, peer: &LanPeer) -> Option<Vec<u8>> {
        self.resume.clone().filter(|_| self.resume_key == Some(peer.key))
    }

    /// The same without the password: the token alone.
    fn token_only(&self) -> Self {
        LanCredentials {
            password: String::new(),
            own_id: self.own_id.clone(),
            resume: self.resume.clone(),
            resume_key: self.resume_key,
        }
    }
}

/// The token of a session lost a moment ago in `password` ([`crate::RESUME_TOKEN`]).
fn resume_token(password: &str) -> Option<&str> {
    let rest = password.strip_prefix(crate::RESUME_TOKEN)?;
    let token = rest.split_once('\n').map_or(rest, |(t, _)| t);
    (!token.is_empty()).then_some(token)
}

/// The password for the exchange on the local network: the password itself, or
/// the one after a reconnection token ([`crate::RESUME_TOKEN`]); `None` for a
/// support ticket or a hand-over token (they need the server) and an empty one.
fn lan_password(password: &str) -> Option<&str> {
    let password = match password.strip_prefix(crate::RESUME_TOKEN) {
        Some(rest) => rest.split_once('\n').map_or("", |(_, p)| p),
        None => password,
    };
    // Tickets and tokens all start with \u{1}, a password never does.
    (!password.is_empty() && !password.starts_with('\u{1}')).then_some(password)
}

/// The search on the local network, started together with the connection to the
/// server.
struct LanTry {
    search: Option<tokio::task::JoinHandle<Vec<nuvira_discovery::Found>>>,
    tag: String,
    device_id: String,
    credentials: Arc<LanCredentials>,
    /// Where this window last reached the computer on the local network, newest
    /// first, when it can be used again ([`LanTry::first`]).
    remembered: Vec<LanPeer>,
    /// A reconnection with a token: an agent of 0.99.17 or before takes it only
    /// through the server, so a refusal on the local network decides nothing.
    resuming: bool,
    /// The window's [`LanResume`], shared with its next attempts.
    resume_state: Arc<Mutex<LanResume>>,
    /// The device key this window last reached the computer with (the server's
    /// word, or proven on the local network): while a place with it is announced
    /// or remembered, only such places are dialed ([`prefer_known`]).
    known_key: Option<[u8; 32]>,
    /// Places where the computer refused for now ([`LanTry::connect`]): kept by
    /// the window when it remembers none, so that its next attempt dials there
    /// at once, next to the server ([`LanTry::fast`]), instead of after the
    /// server failed again (a fresh window refused "previous session closing"
    /// with the server unreachable tried every 5-6 s, PC-RTX 2026-12-18).
    answered_for_now: Vec<LanPeer>,
}

impl LanTry {
    fn start(
        expected: Option<&nuvira_transport::Fingerprint>,
        device_id: &str,
        password: Option<&str>,
        identity: &std::path::Path,
        remembered: Vec<LanPeer>,
        resume_state: Arc<Mutex<LanResume>>,
    ) -> Self {
        let mut lan = Self::new(expected, device_id, password, identity, remembered, resume_state);
        // The usual search, for when the server does not answer; reconnecting to
        // where it was reached last, `fast` searches by itself.
        if lan.usable() && lan.remembered.is_empty() {
            lan.search = Some(tokio::spawn(async {
                nuvira_discovery::scan_all(Duration::from_millis(2500)).await.unwrap_or_default()
            }));
        }
        lan
    }

    fn usable(&self) -> bool {
        !self.credentials.password.is_empty() || self.credentials.resume.is_some()
    }

    /// [`LanTry::start`] without the search.
    fn new(
        expected: Option<&nuvira_transport::Fingerprint>,
        device_id: &str,
        password: Option<&str>,
        identity: &std::path::Path,
        mut remembered: Vec<LanPeer>,
        resume_state: Arc<Mutex<LanResume>>,
    ) -> Self {
        let tag = expected.map(|f| nuvira_discovery::server_tag(f)).unwrap_or_default();
        let resuming = password.is_some_and(|p| p.starts_with(crate::RESUME_TOKEN));
        let state = *resume_state.lock().unwrap_or_else(|e| e.into_inner());
        // Only by ID (not an alias), for a server already known, with a password (a
        // support ticket or a hand-over token need the server).
        let token = password.and_then(resume_token);
        let password = password.and_then(lan_password).unwrap_or_default().to_string();
        let usable = !tag.is_empty() && nuvira_discovery::valid_id(device_id);
        // Not usable: as without a password; refused there already while
        // reconnecting: not tried again there ([`LanResume::password_refused`]).
        let password = match usable && !(resuming && state.password_refused) {
            true => password,
            false => String::new(),
        };
        // The token's secret, for an agent that takes it on the local network too,
        // only that of the session lost (its device key known).
        let resume = token
            .filter(|_| usable && state.agent_key.is_some())
            .map(nuvira_transport::lan::resume_secret_of_token);
        if password.is_empty() {
            // The token alone: only where the session lost was.
            remembered.retain(|p| resume.is_some() && Some(p.key) == state.agent_key);
        }
        let credentials = Arc::new(LanCredentials {
            own_id: own_id(identity, &tag),
            password,
            resume,
            resume_key: state.agent_key,
        });
        LanTry {
            search: None,
            tag,
            device_id: device_id.to_string(),
            credentials,
            remembered,
            resuming,
            resume_state,
            known_key: state.agent_key,
            answered_for_now: Vec::new(),
        }
    }

    /// Nothing matched on the local network while reconnecting with a token and
    /// a password (`refused` is [`decisive`]): the password is not tried there
    /// again until a connection opens, only the token; `None` when the token
    /// cannot be proven there either (nothing more to try on the local network).
    /// Only a refusal by the key of the session lost counts (`key`): a device
    /// announcing the computer's ID with another key (an impostor, or a
    /// computer elsewhere with the same ID) cannot make the window give up its
    /// password on the local network.
    fn password_refused(&self, credentials: &LanCredentials, key: [u8; 32]) -> Option<Arc<LanCredentials>> {
        if !self.resuming || credentials.password.is_empty() || credentials.resume_key != Some(key) {
            return None;
        }
        self.resume_state.lock().unwrap_or_else(|e| e.into_inner()).password_refused = true;
        info!("the password was refused on the local network: only the token is tried there now");
        let token_only = credentials.token_only();
        token_only.resume.is_some().then(|| Arc::new(token_only))
    }

    /// `e` ends the reconnection: the computer of the session lost, which
    /// refused this window's password already ([`LanTry::password_refused`]),
    /// says it keeps no session for its token either ("@agent.reconnect_expired":
    /// the 2 minutes are over, the session was ended there). Nothing is left to
    /// try, through the server neither (it would count the password wrong again):
    /// the window closes with that. Before, it kept dialing every
    /// [`LAN_RETRY`] until the end of its wait (domain VM 2026-12-18: 10
    /// attempts in 3 s, 5 wrong passwords, the key locked, and the 2-minute
    /// message instead of the agent's).
    fn ends_it(&self, e: &anyhow::Error) -> bool {
        self.resuming
            && self.resume_state.lock().unwrap_or_else(|e| e.into_inner()).password_refused
            && e.downcast_ref::<Denied>().is_some_and(|d| d.0 == RECONNECT_EXPIRED)
    }

    /// The window last reached the computer on the local network: [`LanTry::fast`]
    /// together with the server.
    fn first(&self) -> bool {
        !self.remembered.is_empty()
    }

    /// The error shown when neither the local network (`lan`) nor the server
    /// connected: a refusal by the computer on the local network when it counts
    /// (a wrong password: [`LanTry::fast`] gives no other), otherwise the
    /// server's.
    fn worse(&self, lan: anyhow::Error, server: anyhow::Error) -> anyhow::Error {
        match (lan.downcast_ref::<Denied>().is_some() && !self.resuming) || self.ends_it(&lan) {
            true => lan,
            false => server,
        }
    }

    /// Where `found` can be reached without the server with `credentials`, if
    /// it is this computer.
    fn peer_of(&self, found: &nuvira_discovery::Found, credentials: &LanCredentials) -> Option<LanPeer> {
        if found.id != self.device_id || found.server != self.tag || found.port == 0 {
            return None;
        }
        let key = found.key_bytes()?;
        // The token alone proves nothing to another key: not dialed.
        if credentials.password.is_empty()
            && (credentials.resume.is_none() || Some(key) != credentials.resume_key)
        {
            return None;
        }
        let addrs = found.addrs.iter().map(|a| SocketAddr::from((*a, found.port))).collect::<Vec<_>>();
        (!addrs.is_empty()).then_some(LanPeer { addrs, key })
    }

    /// Every place this computer is announced at that `credentials` can be
    /// proven to, each once; only those with the key it is known by when one
    /// of them is announced ([`prefer_known`]).
    fn peers_of(&self, found: &[nuvira_discovery::Found], credentials: &LanCredentials) -> Vec<LanPeer> {
        let mut peers: Vec<LanPeer> = Vec::new();
        for peer in found.iter().filter_map(|f| self.peer_of(f, credentials)) {
            if !peers.contains(&peer) {
                peers.push(peer);
            }
        }
        prefer_known(peers, self.known_key)
    }

    /// `None` when the computer is not announced here for a direct connection.
    /// Every place it is announced at is dialed at once and the first that
    /// connects is used: Windows kept records of agents gone (another name, a
    /// port nobody listens on any more) and a fresh viewer that took the first
    /// one found closed after 5 s without an answer (4 of 4, Lenovo W11
    /// 2026-12-18). `limit`: how long the places are given.
    async fn connect(
        &mut self,
        identity: &Arc<nuvira_transport::identity::Identity>,
        limit: Option<Duration>,
    ) -> Option<Result<Opened>> {
        let found = self.search.take()?.await.ok()?;
        let peers = self.peers_of(&found, &self.credentials);
        if peers.is_empty() {
            return None;
        }
        let addrs: Vec<&SocketAddr> = peers.iter().flat_map(|p| p.addrs.iter()).collect();
        info!(
            ?addrs,
            "no connection through the server: the computer is on the local network, connecting directly"
        );
        let mut attempts = tokio::task::JoinSet::new();
        for peer in &peers {
            let dial = Dial { identity: identity.clone(), dialer: None, answered: None, heard: None };
            let (credentials, peer) = (self.credentials.clone(), peer.clone());
            attempts.spawn(async move { (peer.clone(), direct(dial, credentials, peer).await) });
        }
        let first = async {
            let (mut refused, mut failed) = (None, None);
            // The key whose refusal counts for the window ([`LanTry::password_refused`]).
            let mut refused_by = None;
            while let Some(done) = attempts.join_next().await {
                match done {
                    Ok((_, Ok(mut opened))) => {
                        opened.3.lan_announced = peers;
                        return Ok(opened);
                    }
                    Ok((peer, Err(e))) if decisive(&e) => {
                        if refused_by.is_none() || Some(peer.key) == self.credentials.resume_key {
                            refused_by = Some(peer.key);
                        }
                        refused = Some(e);
                    }
                    Ok((peer, Err(e))) => {
                        // The computer is there and answered "not now": the next
                        // attempt of the window starts there ([`LanTry::fast`]).
                        if answered(&e) && !self.answered_for_now.contains(&peer) {
                            self.answered_for_now.push(peer);
                        }
                        failed = Some(e);
                    }
                    Err(e) => tracing::debug!("attempt on the local network interrupted: {e}"),
                }
            }
            if let Some(key) = refused_by {
                // Not tried with the password again while reconnecting, if the
                // computer of the session lost refused it.
                self.password_refused(&self.credentials, key);
            }
            Err(refused
                .or(failed)
                .unwrap_or_else(|| anyhow::anyhow!("the computer did not answer on the local network")))
        };
        Some(match limit {
            Some(limit) => tokio::time::timeout(limit, first).await.unwrap_or_else(|_| {
                Err(anyhow::anyhow!("the computer did not answer on the local network in time"))
            }),
            None => first.await,
        })
    }

    /// Reconnecting to a computer last reached on the local network: straight to
    /// where it was, and meanwhile searches (`scan`) one after the other in case
    /// it moved (the agent that takes over after a sign-in or a sign-out, or
    /// started again, may listen on another port, and announces itself only once
    /// it runs). A place that does not answer yet is tried again every
    /// [`LAN_REDIAL`] (the next agent starts listening there a moment later),
    /// one that failed or refused for now ([`decisive`] says which refusals
    /// count) after [`LAN_RETRY`]: the agent that is leaving may still answer
    /// there, busy or restarting. The first that connects is used; the others
    /// are dropped. Gives up after [`LAN_FIRST_WAIT`].
    async fn fast<S, F>(&self, identity: Arc<nuvira_transport::identity::Identity>, scan: S) -> Result<Opened>
    where
        S: Fn(Duration) -> F,
        F: std::future::Future<Output = Vec<nuvira_discovery::Found>> + Send + 'static,
    {
        if self.remembered.is_empty() {
            bail!("not reached on the local network before");
        }
        let addrs: Vec<&Vec<SocketAddr>> = self.remembered.iter().map(|p| &p.addrs).collect();
        info!(?addrs, "last reached on the local network: reconnecting there first");
        let deadline = tokio::time::Instant::now() + LAN_FIRST_WAIT;
        let mut attempts = tokio::task::JoinSet::new();
        // Every place remembered at once, as every place announced.
        let mut places: Vec<Place> = self.remembered.iter().cloned().map(Place::new).collect();
        // The places announced by the searches, for the memory.
        let mut announced: Vec<LanPeer> = Vec::new();
        // One search at a time, never aborted: a search stopped halfway would leave
        // the system's DNS-SD request behind (Windows: freed while still in use).
        // Dropped at the end, it finishes by itself.
        let mut search = Some(tokio::spawn(scan(LAN_QUICK_SCAN)));
        let mut last_scan = tokio::time::Instant::now();
        // When the next search starts, once this one is over.
        let mut next_scan = None;
        let mut refused: Option<anyhow::Error> = None;
        let mut failed: Option<anyhow::Error> = None;
        // What the attempts prove: the token alone once the password was refused
        // while reconnecting ([`LanTry::password_refused`]).
        let mut credentials = self.credentials.clone();
        // An attempt was answered ([`Place::drop_unheard_if_heard`]).
        let wake = Arc::new(tokio::sync::Notify::new());
        loop {
            let now = tokio::time::Instant::now();
            for (i, place) in places.iter_mut().enumerate() {
                // Answered at one attempt: the others there go before they reach
                // the agent too. Every attempt sent while nobody listened there
                // used to reach the next agent once it did, 4-6 handshakes it
                // then saw aborted per sign-out (LAB and Lenovo 2026-12-18).
                place.drop_unheard_if_heard();
                if place.due(now) {
                    // At most LAN_LIVE at a place: the oldest goes once it had QUIC's
                    // first repetition (a first packet can be lost: seen on the
                    // NUC's loopback; replaced sooner, an attempt never got through).
                    if place.live.len() >= LAN_LIVE {
                        let oldest = place.live.remove(0);
                        oldest.abort.abort();
                    }
                    // From the same socket each time (a new one is a new flow for
                    // the firewall); a fresh one if it could not be made.
                    if place.dialer.is_none() {
                        match nuvira_transport::lan::Dialer::new(&identity, place.peer.key) {
                            Ok(dialer) => place.dialer = Some(Arc::new(dialer)),
                            Err(e) => tracing::debug!("no endpoint for the local network: {e:#}"),
                        }
                    }
                    let heard = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let on_heard: nuvira_transport::lan::Heard = {
                        let (heard, wake) = (heard.clone(), wake.clone());
                        Arc::new(move || {
                            heard.store(true, std::sync::atomic::Ordering::Relaxed);
                            wake.notify_one();
                        })
                    };
                    let dial = Dial {
                        identity: identity.clone(),
                        dialer: place.dialer.clone(),
                        answered: Some(place.answered.clone()),
                        heard: Some(on_heard),
                    };
                    let (credentials, peer) = (credentials.clone(), place.peer.clone());
                    let abort = attempts.spawn(async move { (i, direct(dial, credentials, peer).await) });
                    place.dialed(now, Attempt { id: abort.id(), abort, heard, started: now, counted: true });
                }
            }
            let next_dial = places.iter().filter_map(|p| p.next(now)).min();
            tokio::select! {
                Some(done) = attempts.join_next_with_id() => match done {
                    Ok((_, (_, Ok(mut opened)))) => {
                        opened.3.lan_announced = announced;
                        return Ok(opened);
                    }
                    Ok((id, (i, Err(e)))) => {
                        let place = &mut places[i];
                        // An attempt dropped meanwhile (it ended before its abort).
                        let Some(at) = place.live.iter().position(|a| a.id == id) else { continue };
                        let attempt = place.live.remove(at);
                        if e.downcast_ref::<Superseded>().is_some() {
                            // Another attempt at this place answered first.
                            continue;
                        }
                        // The one that answered failed: the next one may go on.
                        place.answered.store(false, std::sync::atomic::Ordering::Relaxed);
                        if credentials.resume_key == Some(place.peer.key) && self.ends_it(&e) {
                            // Password and token both refused there: the end.
                            info!(addrs = ?place.peer.addrs, "refused on the local network, the token too: {e:#}");
                            return Err(e);
                        }
                        if decisive(&e) && !self.resuming {
                            // A wrong password: said, if the server does not connect.
                            info!(addrs = ?place.peer.addrs, "refused on the local network: {e:#}");
                            place.refused = true;
                            refused = Some(e);
                        } else if decisive(&e) && credentials.resume_key != Some(place.peer.key) {
                            // Reconnecting, refused by a device with another key than
                            // the session lost's (an impostor, or the same ID
                            // elsewhere): that place is left, the window keeps its
                            // password for the computer (review of cbf151e).
                            info!(addrs = ?place.peer.addrs, "refused on the local network by another device key: {e:#}");
                            place.refused = true;
                            failed = Some(e);
                        } else if decisive(&e) {
                            // Reconnecting with a token: nothing matched. Each wrong
                            // password counts at the agent, so it is not tried again:
                            // the token alone from now on, where it can be proven
                            // (free for the agent: no password at stake); a place
                            // that refused the token alone too is left.
                            info!(addrs = ?place.peer.addrs, "refused on the local network while reconnecting: {e:#}");
                            place.failed = Some(tokio::time::Instant::now());
                            match self.password_refused(&credentials, place.peer.key) {
                                Some(token_only) => credentials = token_only,
                                None => place.refused = true,
                            }
                            failed = Some(e);
                            if credentials.password.is_empty() {
                                for place in &mut places {
                                    // The attempts still under way with the password
                                    // stop (left before their proof: not counted).
                                    for attempt in place.live.drain(..) {
                                        attempt.abort.abort();
                                    }
                                    place.answered.store(false, std::sync::atomic::Ordering::Relaxed);
                                    // The token proves nothing to another key.
                                    if credentials.resume_for(&place.peer).is_none() {
                                        place.refused = true;
                                    }
                                }
                            }
                        } else {
                            // Silence, busy or restarting (the agent leaving there):
                            // as if nobody answered yet.
                            info!(addrs = ?place.peer.addrs, "not connected on the local network yet: {e:#}");
                            place.failed = Some(tokio::time::Instant::now());
                            if leaving(&e) {
                                // The next agent listens there in a moment: dialed
                                // again at a short pace ([`LAN_LEAVING_REDIAL`]).
                                place.leaving = Some(tokio::time::Instant::now());
                            }
                            if answered(&e) {
                                place.refused_for_now(&attempt);
                            }
                            failed = Some(anyhow::anyhow!("{e:#}"));
                        }
                    }
                    // Dropped ones end so; a live one only if it panicked.
                    Err(e) => {
                        for place in &mut places {
                            place.live.retain(|a| a.id != e.id());
                        }
                        if !e.is_cancelled() {
                            tracing::debug!("attempt on the local network interrupted: {e}");
                        }
                    }
                },
                found = async { search.as_mut().expect("search").await }, if search.is_some() => {
                    search = None;
                    // With the credentials in use now: after the switch to the token
                    // alone, places of another key are not even added (they were
                    // dialed every LAN_RETRY for nothing to prove).
                    for peer in self.peers_of(&found.unwrap_or_default(), &credentials) {
                        match announced.iter_mut().find(|p| p.same_place(&peer)) {
                            Some(known) => known.add_addrs(&peer),
                            None => announced.push(peer.clone()),
                        }
                        // Another key while the known one is there: not dialed.
                        let held_back = self
                            .known_key
                            .is_some_and(|k| peer.key != k && places.iter().any(|p| p.peer.key == k));
                        match places.iter_mut().find(|p| p.peer.same_place(&peer)) {
                            // The same place, maybe with an address more.
                            Some(place) => place.peer.add_addrs(&peer),
                            None if held_back => {}
                            None => {
                                info!(addrs = ?peer.addrs, "the computer is announced at another place: connecting there");
                                places.push(Place::new(peer));
                            }
                        }
                    }
                    // The known key announced at last: the places of other keys
                    // found before it stop (left before their proof).
                    hold_back_other_keys(&mut places, self.known_key);
                    // Searched again at once until the end (an agent just started
                    // announces itself a moment later), not more often than every
                    // LAN_QUICK_SCAN (a search that fails at once).
                    let next = (last_scan + LAN_QUICK_SCAN).max(tokio::time::Instant::now());
                    next_scan = (next + LAN_SHORTEST_SCAN <= deadline).then_some(next);
                }
                () = tokio::time::sleep_until(next_scan.unwrap_or(deadline)), if next_scan.is_some() => {
                    next_scan = None;
                    last_scan = tokio::time::Instant::now();
                    let length = LAN_QUICK_SCAN.min(deadline.saturating_duration_since(last_scan));
                    search = Some(tokio::spawn(scan(length)));
                }
                () = tokio::time::sleep_until(next_dial.unwrap_or(deadline)), if next_dial.is_some() => {}
                () = wake.notified() => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        Err(refused
            .or(failed)
            .unwrap_or_else(|| anyhow::anyhow!("the computer did not answer on the local network")))
    }
}

/// Only the places with `known` (the device key the window last reached the
/// computer with) when there is one among `peers`, otherwise all of them: a
/// device announcing the computer's ID with its own key while the computer is
/// announced too gets no attempt (each attempt would let it try up to
/// `MAX_SECRETS` guesses at the password, and one that knows a password shared
/// with the computer would be in the race for the session).
fn prefer_known(mut peers: Vec<LanPeer>, known: Option<[u8; 32]>) -> Vec<LanPeer> {
    if let Some(known) = known
        && peers.iter().any(|p| p.key == known)
    {
        peers.retain(|p| p.key == known);
    }
    peers
}

/// [`prefer_known`] for the places of [`LanTry::fast`]: once a place with the
/// known key is there, the places of other keys are left, their attempts under
/// way stopped.
fn hold_back_other_keys(places: &mut [Place], known: Option<[u8; 32]>) {
    let Some(known) = known else { return };
    if !places.iter().any(|p| p.peer.key == known) {
        return;
    }
    for place in places.iter_mut().filter(|p| p.peer.key != known && !p.refused) {
        info!(addrs = ?place.peer.addrs, "another device key while the computer's is announced: left");
        for attempt in place.live.drain(..) {
            attempt.abort.abort();
        }
        place.refused = true;
    }
}

/// The attempt under way at a [`Place`].
struct Attempt {
    id: tokio::task::Id,
    abort: tokio::task::AbortHandle,
    /// The computer answered it: it is waited for.
    heard: Arc<std::sync::atomic::AtomicBool>,
    started: tokio::time::Instant,
    /// Counted among the place's [`LAN_MAX_DIALS`] ([`Place::dialed`]).
    counted: bool,
}

impl Attempt {
    fn heard(&self) -> bool {
        self.heard.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// A place where [`LanTry::fast`] tries to reach the computer, and how it went.
struct Place {
    peer: LanPeer,
    /// The endpoint of its attempts, one after the other.
    dialer: Option<Arc<nuvira_transport::lan::Dialer>>,
    /// The attempts under way, oldest first, at most [`LAN_LIVE`].
    live: Vec<Attempt>,
    /// When the last attempt started, and how many there were.
    last: Option<tokio::time::Instant>,
    dials: u32,
    /// When the last attempt failed for now (silence, busy, restarting).
    failed: Option<tokio::time::Instant>,
    /// Refused for good (a wrong password): not tried again.
    refused: bool,
    /// When the agent there last refused because it is leaving ([`leaving`]),
    /// and the attempts made at [`LAN_LEAVING_REDIAL`] since the first such.
    leaving: Option<tokio::time::Instant>,
    leaving_dials: u32,
    /// Attempts the agent there answered with a refusal for now (busy, its own
    /// session closing, leaving): not among the [`LAN_MAX_DIALS`], which keep
    /// silent attempts from all reaching the next agent at once; at most
    /// [`LAN_FOR_NOW_DIALS`] instead.
    for_now: u32,
    /// One of its attempts got an answer: the others under way stop there
    /// ([`Superseded`]) instead of each going through the whole exchange (2-3
    /// at once when the next agent started listening, Lenovo W11 2026-12-18).
    answered: Arc<std::sync::atomic::AtomicBool>,
}

impl Place {
    fn new(peer: LanPeer) -> Self {
        Place {
            peer,
            dialer: None,
            live: Vec::new(),
            last: None,
            dials: 0,
            failed: None,
            refused: false,
            leaving: None,
            leaving_dials: 0,
            for_now: 0,
            answered: Default::default(),
        }
    }

    /// The agent there refused a moment ago because it is leaving: the next one
    /// takes the same port within a few hundred ms (Lenovo W11 2026-12-18:
    /// 22-301 ms, twice 1.2 s). Attempts then follow every
    /// [`LAN_LEAVING_REDIAL`] for [`LAN_LEAVING_FAST`], at most
    /// [`LAN_LEAVING_DIALS`], the oldest unanswered one replaced: an attempt
    /// sent while nobody listened there yet is answered only when QUIC repeats
    /// it (~1 s), and after 3 under way the next waited for the oldest to be
    /// 2.5 s old; the next attempt after such a refusal came 1.4 s later.
    fn leaving_fast(&self, now: tokio::time::Instant) -> bool {
        self.leaving.is_some_and(|t| now < t + LAN_LEAVING_FAST) && self.leaving_dials < LAN_LEAVING_DIALS
    }

    /// When the next attempt is due: at once the first time, [`LAN_RETRY`] after
    /// one that failed for now, [`LAN_REDIAL`] after one still without an answer
    /// (the computer may start listening there meanwhile), never while one the
    /// computer answered goes on; at most [`LAN_MAX_DIALS`].
    fn next(&self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        if self.refused || self.for_now >= LAN_FOR_NOW_DIALS {
            return None;
        }
        let fast = self.leaving_fast(now);
        if self.dials >= LAN_MAX_DIALS && !fast {
            return None;
        }
        let Some(last) = self.last else { return Some(now) };
        if self.live.iter().any(Attempt::heard) {
            return None;
        }
        if fast {
            return Some(last + LAN_LEAVING_REDIAL);
        }
        match (self.live.first(), self.failed) {
            (Some(oldest), _) if self.live.len() >= LAN_LIVE => {
                Some((last + LAN_REDIAL).max(oldest.started + LAN_STALE))
            }
            (Some(_), _) => Some(last + LAN_REDIAL),
            (None, Some(failed)) => Some(failed + LAN_RETRY),
            (None, None) => Some(last + LAN_RETRY),
        }
    }

    /// `attempt` was answered with a refusal for now: it does not count among
    /// the silent ones. A window refused "previous session closing" dialed its
    /// 10 in 2.5 s, then nothing until the end of its 5 s, then waited for the
    /// server (PC-RTX 2026-12-18).
    fn refused_for_now(&mut self, attempt: &Attempt) {
        if attempt.counted {
            self.dials = self.dials.saturating_sub(1);
        }
        self.for_now += 1;
    }

    /// One attempt was answered: the ones that were not are dropped.
    fn drop_unheard_if_heard(&mut self) {
        if self.live.iter().any(Attempt::heard) {
            self.live.retain(|a| {
                if !a.heard() {
                    a.abort.abort();
                }
                a.heard()
            });
        }
    }

    fn due(&self, now: tokio::time::Instant) -> bool {
        self.next(now).is_some_and(|t| t <= now)
    }

    fn dialed(&mut self, now: tokio::time::Instant, mut attempt: Attempt) {
        self.last = Some(now);
        attempt.counted = !self.leaving_fast(now);
        match attempt.counted {
            true => self.dials += 1,
            false => self.leaving_dials += 1,
        }
        self.live.push(attempt);
        self.failed = None;
    }
}

/// The agent there answered with a refusal for now (busy, its own session
/// closing, leaving), not a wrong password ([`decisive`]).
fn answered(e: &anyhow::Error) -> bool {
    leaving(e)
        || e.downcast_ref::<ForNow>().is_some()
        || (e.downcast_ref::<Denied>().is_some() && !decisive(e))
}

/// A refusal for now that is not a [`Denied`]: the agent's own session with this
/// viewer is still closing there ("@agent.previous_closing"); its text is the
/// message, as before (`Rejoin::of_reason`).
#[derive(Debug)]
struct ForNow(String);

impl std::fmt::Display for ForNow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForNow {}

/// The agent there refused because it is leaving: before its handshake
/// ([`nuvira_transport::lan::Refused`], `incoming.refuse()`), or after the
/// viewer's introduction ("@agent.restarting").
fn leaving(e: &anyhow::Error) -> bool {
    e.downcast_ref::<nuvira_transport::lan::Refused>().is_some()
        || e.downcast_ref::<Denied>().is_some_and(|d| d.0 == "@agent.restarting")
}

/// The server's answer when its lists of who may connect (NuviraHub Pro) refuse
/// the viewer, before the computer hears of it (`ext.NotAllowed`).
const NOT_ALLOWED: &str = "@agent.not_allowed";

/// The server refused the connection by its lists of who may connect: final, the
/// local network is not tried instead (live test of A1 on Linux, 2026-12-21: the
/// viewer went on to the computer there and showed the local network's vague
/// "wrong password, or not the computer it claims to be").
fn server_decided(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Denied>().is_some_and(|d| d.0 == NOT_ALLOWED)
}

/// A refusal on the local network that counts (shown if the server does not
/// connect either): a wrong password, or nothing matched. Busy, restarting, a
/// session closing there come from an agent that is leaving as often as not
/// during a reconnection: tried again.
/// The error shown when the server failed and the computer, announced on the
/// local network, did not connect there either: the computer's own answer there
/// (a refusal, "not now"), otherwise the server's. A place that did not answer
/// says nothing about why the session failed and hid the server's reason (a
/// server not reachable showed "the computer did not answer on the local network
/// in time", LAB 2026-12-21).
fn shown_after_server_failed(resuming: bool, server: anyhow::Error, lan: anyhow::Error) -> anyhow::Error {
    match !resuming && lan_answered(&lan) {
        true => lan,
        false => server,
    }
}

/// The computer on the local network answered (a refusal, "not now"): its word
/// ends the attempt there. Otherwise it was not reached (no answer, no
/// connection), and the server may still connect.
fn lan_answered(e: &anyhow::Error) -> bool {
    decisive(e) || answered(e)
}

fn decisive(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Denied>()
        .is_some_and(|d| matches!(d.0.as_str(), "@agent.wrong_password" | "@viewer.lan_refused"))
}

/// Reconnecting to a computer last reached on the local network: how long it is
/// tried there (the server is tried at the same time). The window starts the
/// next attempt at once after it (`Rejoin`): the server is asked no more often
/// than before (4 s here, then a 1 s pause).
pub(crate) const LAN_FIRST_WAIT: Duration = Duration::from_secs(5);

/// Each of the searches of [`LanTry::fast`], one after the other.
const LAN_QUICK_SCAN: Duration = Duration::from_millis(700);
/// No search shorter than this is started before the end.
const LAN_SHORTEST_SCAN: Duration = Duration::from_millis(300);
/// A place without an answer yet is tried again after this, next to the attempt
/// under way (QUIC repeats its first packet only after ~1 s, then 2 s).
const LAN_REDIAL: Duration = Duration::from_millis(500);
/// A place that failed or refused for now is tried again after this.
const LAN_RETRY: Duration = Duration::from_millis(250);
/// After the agent there refused because it is leaving ([`Place::leaving_fast`]):
/// the pace of the attempts, for how long after the last such refusal, and how
/// many at most in one [`LanTry::fast`].
const LAN_LEAVING_REDIAL: Duration = Duration::from_millis(150);
const LAN_LEAVING_FAST: Duration = Duration::from_millis(2000);
const LAN_LEAVING_DIALS: u32 = 16;
/// Attempts answered with a refusal for now at one place at most, in one
/// [`LanTry::fast`] ([`Place::refused_for_now`]): one every [`LAN_RETRY`].
const LAN_FOR_NOW_DIALS: u32 = 20;
/// Attempts under way at one place at most ([`LanTry::fast`]); the oldest
/// without an answer is replaced once it is [`LAN_STALE`] old (QUIC repeats a
/// first packet after ~1 s, then ~2 s later).
const LAN_LIVE: usize = 3;
const LAN_STALE: Duration = Duration::from_millis(2500);
/// The agent keeps no session for the token offered (`resume::RECONNECT_EXPIRED`).
const RECONNECT_EXPIRED: &str = "@agent.reconnect_expired";

/// Attempts at one place at most, in [`LAN_FIRST_WAIT`] (one every
/// [`LAN_REDIAL`] while none answers: an attempt sent before the computer
/// listened is answered only when QUIC repeats it).
const LAN_MAX_DIALS: u32 = 10;

impl LanPeer {
    /// The same agent's listener: the same key and an address in common (an
    /// announcement may list the addresses in another order, or one more).
    fn same_place(&self, other: &LanPeer) -> bool {
        self.key == other.key && self.addrs.iter().any(|a| other.addrs.contains(a))
    }

    fn add_addrs(&mut self, other: &LanPeer) {
        for a in &other.addrs {
            if !self.addrs.contains(a) {
                self.addrs.push(*a);
            }
        }
    }
}

/// An attempt that stopped because another one at the same place got there
/// first ([`Place::answered`]).
#[derive(Debug)]
struct Superseded;

impl std::fmt::Display for Superseded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another attempt at the same place answered first")
    }
}

impl std::error::Error for Superseded {}

/// The agent's answer on the local network while this viewer's own session
/// there is closing ([`direct`]).
const PREVIOUS_CLOSING: &str = "@agent.previous_closing";

/// How [`direct`] dials: from `dialer` (else an endpoint of its own); `answered`
/// is shared by the attempts at the same place (only the first that connects
/// goes on), `heard` set once the computer answers.
struct Dial {
    identity: Arc<nuvira_transport::identity::Identity>,
    dialer: Option<Arc<nuvira_transport::lan::Dialer>>,
    answered: Option<Arc<std::sync::atomic::AtomicBool>>,
    heard: Option<nuvira_transport::lan::Heard>,
}

/// The connection to the computer at `peer` without the server: the password
/// proven with SPAKE2 (docs/49-lan-discovery.md).
async fn direct(dial: Dial, credentials: Arc<LanCredentials>, peer: LanPeer) -> Result<Opened> {
    use nuvira_transport::lan;
    let Dial { identity, dialer, answered, heard } = dial;
    // The token's secret only to the key of the session lost; without a password
    // nothing else could be proven: such a place is not even dialed.
    let resume = credentials.resume_for(&peer);
    if credentials.password.is_empty() && resume.is_none() {
        bail!("nothing to prove to the device at {:?} on the local network", peer.addrs);
    }
    let dialer = match dialer {
        Some(dialer) => dialer,
        None => Arc::new(lan::Dialer::new(&identity, peer.key)?),
    };
    let conn = dialer.connect(&peer.addrs, heard).await?;
    if answered.is_some_and(|a| a.swap(true, std::sync::atomic::Ordering::Relaxed)) {
        conn.close(0u32.into(), b"superseded");
        return Err(Superseded.into());
    }
    let (send, recv) = conn.open_bi().await?;
    let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
    let hello = nuvira_proto::v1::LanHello {
        viewer_id: credentials.own_id.clone(),
        viewer_name: nuvira_transport::device_name(),
        app_version: env!("CARGO_PKG_VERSION").into(),
        resume: resume.is_some(),
        takes_tokens: true,
        no_password: credentials.password.is_empty(),
    };
    lan::send_hello(&mut tx, hello).await?;
    let password = &credentials.password;
    if let Err(message) = lan::viewer_exchange_with(&conn, &mut tx, &mut rx, password, resume).await? {
        conn.close(0u32.into(), b"refused");
        // Its own session there is still closing (this window, or the one before
        // it, vanished a moment ago): asked again, as through the server
        // (`Rejoin::Closing`), not refused (the agent answered busy before).
        if message == PREVIOUS_CLOSING {
            return Err(ForNow(nuvira_i18n::message(&message)).into());
        }
        // Nothing matched: a wrong password, or not the computer it claims to be.
        let message = if message.is_empty() { "@viewer.lan_refused".to_string() } else { message };
        return Err(Denied(message).into());
    }
    let remote = nuvira_transport::p2p::canonical(conn.remote_address());
    info!(%remote, "connected on the local network without the server");
    let info = PathInfo {
        path: "lan",
        session_id: None,
        credentials: None,
        agent_key: Some(peer.key),
        lan: Some(peer),
        lan_announced: Vec::new(),
    };
    Ok((conn, true, None, info))
}

/// The viewer's Hello took this long after the connection opened: said, with
/// the printer and microphone checks apart. The sound output opened before it
/// once held it back 2.6 s (`audio::Opening`).
const SLOW_TO_HELLO: Duration = Duration::from_millis(300);

/// The window's [`crate::REOPEN`] mark before `password`: whether there was one,
/// and the password without it.
pub(super) fn split_reopen(password: Option<String>) -> (bool, Option<String>) {
    match password {
        Some(p) => match p.strip_prefix(crate::REOPEN) {
            Some(rest) => (true, Some(rest.to_string()).filter(|r| !r.is_empty())),
            None => (false, Some(p)),
        },
        None => (false, None),
    }
}

/// Waits for the viewer to drop the input channel (the events sent meanwhile, before
/// the session starts, are discarded).
pub(super) async fn viewer_gone(input_rx: &mut mpsc::UnboundedReceiver<InputEvent>) {
    while input_rx.recv().await.is_some() {}
}

/// Why the agent closed the connection, when it says it ("@key", translated):
/// e.g. the screen of a Linux computer is locked.
pub(super) async fn agent_reason(conn: &nuvira_transport::Connection) -> Option<String> {
    let closed = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await.ok()?;
    let quinn::ConnectionError::ApplicationClosed(close) = closed else { return None };
    let reason = std::str::from_utf8(&close.reason).ok()?;
    reason.starts_with('@').then(|| nuvira_i18n::message(reason))
}

/// Closes the connection and gives the close message time to leave: without it the
/// agent would notice only at the timeout and stay "busy" in the meantime.
pub(super) async fn close(conn: &nuvira_transport::Connection) {
    conn.close(0u32.into(), b"end of session");
    let _ = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
    // With the WebSocket tunnel datagrams go through a queue emptied by a task:
    // a moment for the close message to really leave.
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// What the viewer sends as `Auth` for `password`: a support ticket, a hand-over
/// token, the token of a session lost with the network followed by the password
/// ([`crate::RESUME_TOKEN`]), or the password itself.
fn auth_of(password: &str) -> nuvira_proto::v1::Auth {
    use nuvira_proto::v1::Auth;
    if let Some(ticket) = password.strip_prefix(crate::SUPPORT_TICKET) {
        Auth { support_ticket: ticket.into(), ..Default::default() }
    } else if let Some(token) = password.strip_prefix(crate::HANDOVER_TOKEN) {
        Auth { handover: token.into(), ..Default::default() }
    } else if let Some(rest) = password.strip_prefix(crate::RESUME_TOKEN) {
        let (token, password) = rest.split_once('\n').unwrap_or((rest, ""));
        // A ticket or a hand-over token is not a password: the token alone.
        let password = match password.starts_with('\u{1}') {
            true => String::new(),
            false => password.to_string(),
        };
        Auth { resume: token.into(), password, ..Default::default() }
    } else {
        Auth { password: password.into(), ..Default::default() }
    }
}

/// From the connection to the start of the session: introductions, password (and the
/// confirmation at the remote PC), video format, input and video channels.
pub(super) async fn handshake(
    conn: &nuvira_transport::Connection,
    direct: bool,
    password: Option<String>,
    proxy: &EventLoopProxy<NetEvent>,
    (terminal_only, no_screen): (bool, bool),
    audio: &super::audio::Opening,
    reopen: bool,
) -> Result<(FramedSend, FramedRecv, Option<FramedSend>, Option<FramedRecv>, bool, (bool, bool))> {
    let t0 = std::time::Instant::now();
    let (send, recv) = conn.open_bi().await?;
    let mut ctrl_tx = FramedSend::new(send);
    let mut ctrl_rx = FramedRecv::new(recv);
    // Asked of the system before the Hello: said when slow, with the rest of the
    // way to the Hello (the agent waits for it, see `SLOW_TO_HELLO`).
    let t_checks = std::time::Instant::now();
    // Switch sides: the window shows the technician's screen to the person whose
    // computer is controlled. Picture, keyboard and mouse, nothing of this
    // computer to the other one.
    let screen_only = crate::shows_other_side();
    let tools_too = !terminal_only && !screen_only;
    let print = tools_too && crate::printing::available();
    let microphone = tools_too && nuvira_audio::microphone::available();
    let checks = t_checks.elapsed();

    ctrl_tx
        .send(&control(Msg::Hello(Hello {
            protocol_version: nuvira_proto::PROTOCOL_VERSION,
            device_name: nuvira_transport::device_name(),
            os: std::env::consts::OS.into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            // Prototype: video as datagrams with error correction (nuvira_transport::fec).
            video_datagrams: std::env::var_os("NUVIRA_VIDEO_FEC").is_some()
                && conn.max_datagram_size().is_some(),
            terminal_only,
            print,
            recording: !terminal_only,
            audio: audio.wanted() && !terminal_only && conn.max_datagram_size().is_some(),
            // The remote pointer drawn here: its shape as this computer's pointer.
            cursor: !terminal_only && std::env::var_os("NUVIRA_NO_CURSOR").is_none(),
            // Shapes kept by serial and taken as PNG (NUVIRA_NO_CURSOR_CACHE: as a
            // viewer of 0.26, for tests).
            cursor_cache: std::env::var_os("NUVIRA_NO_CURSOR_CACHE").is_none(),
            // Files copied there offered on this clipboard, and the other way.
            clipboard_files: tools_too,
            // A session handed over to this viewer is taken over (it connects again).
            handover: !terminal_only,
            // Switch sides: this program can show its own screen (the app's).
            switch_sides: tools_too && crate::REVERSE_HOST.get().is_some(),
            // The two-factor code is asked for (CodeRequired).
            two_factor: true,
            // The technician's microphone can be sent (SetMicrophone).
            microphone,
            // The end by the person at the PC comes as "@agent.ended_at_computer".
            end_reason: true,
            // It can use the system tools; with terminal_only, a session without the
            // screen with all the tools (`--terminal` alone keeps the terminal session).
            system_tools: tools_too || no_screen,
            // It can show the remote camera (S5) in a window of its own: not in the
            // sessions without the screen.
            camera: tools_too,
            // It has the saved credentials' window (S6): not without the screen.
            credentials: tools_too,
            // When the agent at the sign-in screen ends (someone signed in) it says
            // so, and the window connects again to the desktop's agent by itself.
            signin_reconnect: !terminal_only,
            // When the session in progress there is closing (its viewer vanished)
            // the window waits and asks again for a session of its own.
            waits_while_closing: !terminal_only,
            // After a network loss it connects again by itself with the agent's
            // token (ResumeToken), for up to 2 minutes.
            auto_reconnect: !terminal_only,
            // Reopening by itself a session whose end did not arrive
            // ([`crate::REOPEN`]): refused if it ended at the computer.
            reopen,
            // Files dragged out of the picture are dragged on, here (A15 b).
            drag_out: tools_too && nuvira_clipboard::drag::can_start(),
            ..Default::default()
        })))
        .await?;
    if t0.elapsed() >= SLOW_TO_HELLO {
        info!(
            took_ms = t0.elapsed().as_millis() as u64,
            checks_ms = checks.as_millis() as u64,
            "slow from the connection to the Hello sent to the computer"
        );
    }
    let Some(ControlMessage { msg: Some(Msg::Hello(agent)) }) = ctrl_rx.recv().await? else {
        bail!("the agent did not introduce itself");
    };
    if agent.password_required {
        let password = password.with_context(|| nuvira_i18n::t("viewer.password_required"))?;
        let auth = auth_of(&password);
        ctrl_tx.send(&control(Msg::Auth(auth.clone()))).await?;
        let mut answer = ctrl_rx.recv().await?;
        // The password was right and the computer also wants a two-factor code.
        if let Some(ControlMessage { msg: Some(Msg::CodeRequired(_)) }) = answer {
            info!("the remote computer asks for the two-factor code");
            let code = match std::env::var("NUVIRA_CODE").ok().filter(|c| !c.is_empty()) {
                Some(code) => Some(code),
                None => {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let _ = proxy.send_event(NetEvent::CodeRequired(tx));
                    rx.await.ok().flatten()
                }
            };
            let Some(code) = code else {
                return Err(Denied("@viewer.code_cancelled".into()).into());
            };
            ctrl_tx.send(&control(Msg::Auth(nuvira_proto::v1::Auth { code, ..auth }))).await?;
            answer = ctrl_rx.recv().await?;
        }
        if let Some(ControlMessage { msg: Some(Msg::ConfirmationPending(_)) }) = answer {
            info!("waiting for the person at the remote computer to accept");
            let _ = proxy.send_event(NetEvent::ConfirmationPending);
            answer = ctrl_rx.recv().await?;
        }
        match answer {
            Some(ControlMessage { msg: Some(Msg::AuthResult(r)) }) if r.ok => {}
            Some(ControlMessage { msg: Some(Msg::AuthResult(r)) }) => return Err(Denied(r.message).into()),
            _ => bail!("no answer to the password"),
        }
    }
    // Terminal only, or without the screen: no video and no input channel.
    if terminal_only {
        // The agent gives the session without the screen with all the tools; an older
        // one (or one without the tools) the terminal only.
        let tools = no_screen && agent.system_tools;
        if !tools && !agent.terminal {
            bail!("{}", nuvira_i18n::t("viewer.terminal_unavailable"));
        }
        info!(agent = agent.device_name, tools, "connected (without the screen)");
        let _ = proxy.send_event(NetEvent::Connected {
            agent: agent.device_name,
            direct,
            width: 0,
            height: 0,
            // In the session without the screen the agent offers the file manager.
            file_manager: tools && agent.file_manager,
            secure_attention: false,
            remote_mac: agent.os == "macos",
            remote_windows: remote_is_windows(&agent.os),
            remote_phone: false,
            privacy: false,
            terminal: agent.terminal,
            tunnel: agent.tunnel,
            restart: false,
            restart_users: false,
            print: false,
            recording: false,
            recording_required: false,
            resolution: false,
            audio: false,
            switch_sides: false,
            lock_on_end: false,
            wallpaper: false,
            restart_safe_mode: false,
            microphone: false,
            annotations: false,
            system_tools: tools,
            camera: false,
            credentials: false,
            can_elevate: false,
            elevated: agent.elevated,
        });
        return Ok((ctrl_tx, ctrl_rx, None, None, false, (false, false)));
    }
    let Some(ControlMessage { msg: Some(Msg::VideoFormat(format)) }) = ctrl_rx.recv().await? else {
        bail!("missing video format");
    };
    info!(
        agent = agent.device_name,
        w = format.width,
        h = format.height,
        video_datagrams = agent.video_datagrams,
        "connected"
    );
    let video_datagrams = agent.video_datagrams;
    // The player is not waited for (`audio::Opening`): the session starts and
    // plays the sound once it is open, or says there is none (`NetEvent::NoSound`).
    let audio = audio.wanted();
    let _ = proxy.send_event(NetEvent::Connected {
        agent: agent.device_name,
        direct,
        width: format.width,
        height: format.height,
        file_manager: agent.file_manager,
        // Older agents send no system: they are all Windows. A Windows agent not
        // started by the service says it cannot (older ones never do).
        secure_attention: (agent.os.is_empty() || agent.os == "windows") && !agent.no_secure_attention,
        remote_mac: agent.os == "macos",
        remote_windows: remote_is_windows(&agent.os),
        remote_phone: agent.text && agent.os == "android",
        privacy: agent.privacy_mode,
        terminal: agent.terminal,
        tunnel: agent.tunnel,
        restart: agent.restart,
        restart_users: agent.restart && agent.restart_users,
        print: agent.print,
        recording: agent.recording,
        recording_required: agent.recording_required,
        resolution: agent.resolution,
        audio: audio && agent.audio,
        switch_sides: agent.switch_sides && crate::REVERSE_HOST.get().is_some(),
        lock_on_end: agent.lock_on_end,
        wallpaper: agent.wallpaper,
        restart_safe_mode: agent.restart && agent.restart_safe_mode,
        microphone: agent.microphone && microphone,
        annotations: agent.annotations && !terminal_only,
        system_tools: agent.system_tools,
        camera: agent.camera && !terminal_only,
        credentials: agent.credentials && !terminal_only,
        can_elevate: agent.can_elevate,
        elevated: agent.elevated,
    });

    let input_tx = FramedSend::new(conn.open_uni().await?);
    tracing::debug!("input channel open");
    // With datagrams there is no video stream.
    let video_rx = match video_datagrams {
        true => None,
        false => Some(FramedRecv::new(conn.accept_uni().await?)),
    };
    tracing::debug!("video channel accepted");
    Ok((ctrl_tx, ctrl_rx, Some(input_tx), video_rx, agent.audio, (agent.clipboard_files, agent.drag_out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After a network loss the token and the password both go: the agent takes
    /// the token, or else checks the password without asking anyone.
    #[test]
    fn the_token_goes_with_the_password() {
        let auth = auth_of(&format!("{}abc\nsecret", crate::RESUME_TOKEN));
        assert_eq!((auth.resume.as_str(), auth.password.as_str()), ("abc", "secret"));
        let auth = auth_of(&format!("{}abc\n", crate::RESUME_TOKEN));
        assert_eq!((auth.resume.as_str(), auth.password.as_str()), ("abc", ""));
        // A session taken over: its hand-over token was used, it is no password.
        let auth = auth_of(&format!("{}abc\n{}tok", crate::RESUME_TOKEN, crate::HANDOVER_TOKEN));
        assert_eq!((auth.resume.as_str(), auth.password.as_str(), auth.handover.as_str()), ("abc", "", ""));
        let auth = auth_of("plain");
        assert_eq!((auth.resume.as_str(), auth.password.as_str()), ("", "plain"));
        let auth = auth_of(&format!("{}tok", crate::HANDOVER_TOKEN));
        assert_eq!(auth.handover, "tok");
    }

    /// On the local network the password is proven before anything else: after a
    /// reconnection token the password that follows it; never a ticket or a token.
    #[test]
    fn the_local_network_proves_the_password_after_the_token() {
        assert_eq!(lan_password("secret"), Some("secret"));
        assert_eq!(lan_password(&format!("{}abc\nsecret", crate::RESUME_TOKEN)), Some("secret"));
        assert_eq!(lan_password(&format!("{}abc\n", crate::RESUME_TOKEN)), None);
        assert_eq!(lan_password(&format!("{}abc", crate::RESUME_TOKEN)), None);
        let taken = format!("{}abc\n{}tok", crate::RESUME_TOKEN, crate::HANDOVER_TOKEN);
        assert_eq!(lan_password(&taken), None);
        assert_eq!(lan_password(&format!("{}tok", crate::HANDOVER_TOKEN)), None);
        assert_eq!(lan_password(&format!("{}t", crate::SUPPORT_TICKET)), None);
        assert_eq!(lan_password(""), None);
    }

    const ID: &str = "123456789";
    const SERVER: [u8; 32] = [7; 32];

    fn identity(name: &str) -> Arc<nuvira_transport::identity::Identity> {
        let dir = std::env::temp_dir().join(format!("nuvira-lanfast-{}-{name}", std::process::id()));
        Arc::new(nuvira_transport::identity::Identity::load_or_create(&dir.join("device.key")).unwrap())
    }

    fn found(port: u16, key: &[u8; 32]) -> nuvira_discovery::Found {
        nuvira_discovery::Found {
            id: ID.into(),
            server: nuvira_discovery::server_tag(&SERVER),
            port,
            key: key.iter().map(|b| format!("{b:02x}")).collect(),
            addrs: vec![std::net::Ipv4Addr::LOCALHOST],
            ..Default::default()
        }
    }

    fn lan_try(password: &str, remembered: Option<LanPeer>) -> LanTry {
        // The session lost was there.
        let state = LanResume { agent_key: remembered.as_ref().map(|p| p.key), password_refused: false };
        lan_try_in(password, remembered, Arc::new(Mutex::new(state)))
    }

    fn lan_try_in(password: &str, remembered: Option<LanPeer>, state: Arc<Mutex<LanResume>>) -> LanTry {
        let path =
            std::env::temp_dir().join(format!("nuvira-lanfast-{}-none/viewer.key", std::process::id()));
        LanTry::new(Some(&SERVER), ID, Some(password), &path, remembered.into_iter().collect(), state)
    }

    /// Only this computer's announcement with a direct port, on this server.
    #[test]
    fn only_this_computer_is_reached() {
        let lan = lan_try("secret", None);
        let key = [3; 32];
        let peer = lan.peer_of(&found(5000, &key), &lan.credentials).unwrap();
        assert_eq!(peer, LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5000))], key });
        assert_eq!(lan.peer_of(&found(0, &key), &lan.credentials), None, "no direct connection");
        assert_eq!(
            lan.peer_of(
                &nuvira_discovery::Found { id: "987654321".into(), ..found(5000, &key) },
                &lan.credentials
            ),
            None
        );
        assert_eq!(
            lan.peer_of(
                &nuvira_discovery::Found { server: "other".into(), ..found(5000, &key) },
                &lan.credentials
            ),
            None
        );
        assert_eq!(
            lan.peer_of(
                &nuvira_discovery::Found { key: String::new(), ..found(5000, &key) },
                &lan.credentials
            ),
            None
        );
    }

    /// Reached first on the local network only when the window was there last
    /// and the password, or the token of the session it lost, can be proven
    /// there.
    #[test]
    fn the_local_network_first_only_after_being_there() {
        let peer = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5000))], key: [3; 32] };
        assert!(!lan_try("secret", None).first());
        assert!(lan_try("secret", Some(peer.clone())).first());
        assert!(!lan_try(&format!("{}tok", crate::HANDOVER_TOKEN), Some(peer.clone())).first());
        assert!(lan_try(&format!("{}abc\nsecret", crate::RESUME_TOKEN), Some(peer.clone())).first());
        // The token alone (a session let in with a support ticket, say).
        assert!(lan_try(&format!("{}abc\n", crate::RESUME_TOKEN), Some(peer.clone())).first());
        assert!(!lan_try(&format!("{}\n", crate::RESUME_TOKEN), Some(peer.clone())).first());
        let with_ticket = format!("{}abc\n{}t", crate::RESUME_TOKEN, crate::SUPPORT_TICKET);
        let lan = lan_try(&with_ticket, Some(peer.clone()));
        assert!(lan.credentials.password.is_empty());
        assert_eq!(lan.credentials.resume, Some(nuvira_transport::lan::resume_secret_of_token("abc")));
        // An alias, or a server never met: no.
        let path = std::env::temp_dir().join("nuvira-lanfast-none.key");
        assert!(
            !LanTry::new(
                Some(&SERVER),
                "alias",
                Some("secret"),
                &path,
                vec![peer.clone()],
                Default::default()
            )
            .first()
        );
        assert!(
            !LanTry::new(None, ID, Some("secret"), &path, vec![peer.clone()], Default::default()).first()
        );
        let token = format!("{}abc\nsecret", crate::RESUME_TOKEN);
        assert!(
            LanTry::new(None, ID, Some(&token), &path, vec![peer], Default::default())
                .credentials
                .resume
                .is_none()
        );
    }

    /// Neither way connected: a refusal on the local network is shown, unless it
    /// is a reconnection with a token (taken only through the server).
    #[test]
    fn the_error_that_counts() {
        let denied = || anyhow::Error::from(Denied("@agent.wrong_password".into()));
        let server = || anyhow::anyhow!("server");
        let silent = || anyhow::anyhow!("silent");
        let lan = lan_try("secret", None);
        assert!(lan.worse(denied(), server()).downcast_ref::<Denied>().is_some());
        assert_eq!(lan.worse(silent(), server()).to_string(), "server");
        let lan = lan_try(&format!("{}abc\nsecret", crate::RESUME_TOKEN), None);
        assert_eq!(lan.worse(denied(), server()).to_string(), "server");
    }

    #[test]
    fn the_memory_is_shared_by_the_clones() {
        let memory = LanMemory::default();
        let peer = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5000))], key: [3; 32] };
        memory.clone().remember(Some(&peer), &[], Some(peer.key));
        assert_eq!(memory.get(), vec![peer]);
        assert!(memory.remembered());
        memory.clone().remember(None, &[], None);
        assert_eq!(memory.get(), Vec::new());
        assert!(!memory.remembered());
    }

    /// The last places of the same agent key, newest first: a temporary port
    /// reached does not push the usual one out (LAB 2026-12-18, bug B).
    #[test]
    fn the_last_places_are_remembered() {
        let at = |port: u16| SocketAddr::from(([192, 168, 1, 5], port));
        let place = |port: u16, key: u8| LanPeer { addrs: vec![at(port)], key: [key; 32] };
        let (usual, temporary, other) = (place(50163, 3), place(56297, 3), place(57450, 3));
        // The first time: the usual port, announced.
        let held = remembered_places(&[], Some(&usual), std::slice::from_ref(&usual));
        assert_eq!(held, vec![usual.clone()]);
        // Reached on the temporary port while the usual one was announced (the
        // agent before still held it): the temporary first, the usual one kept.
        let held = remembered_places(&held, Some(&temporary), std::slice::from_ref(&usual));
        assert_eq!(held, vec![temporary.clone(), usual.clone()]);
        // Nothing announced, the usual one held before: kept too.
        assert_eq!(
            remembered_places(std::slice::from_ref(&usual), Some(&temporary), &[]),
            vec![temporary.clone(), usual.clone()]
        );
        // Reached at the usual port again: it comes first, the temporary one stays
        // behind it (by recency only).
        let held = remembered_places(&held, Some(&usual), std::slice::from_ref(&usual));
        assert_eq!(held, vec![usual.clone(), temporary.clone()]);
        // Reached where it was announced: other places announced (records left
        // behind by agents gone) are not taken in.
        let held = remembered_places(&held, Some(&usual), &[usual.clone(), other.clone()]);
        assert_eq!(held, vec![usual.clone(), temporary.clone()]);
        // At most three, newest first.
        let held = remembered_places(&held, Some(&other), &[]);
        assert_eq!(held, vec![other.clone(), usual.clone(), temporary.clone()]);
        let fourth = place(59539, 3);
        assert_eq!(remembered_places(&held, Some(&fourth), &[]), vec![fourth, other.clone(), usual.clone()]);
        // The same place with an address more: once, with both addresses.
        let both = LanPeer { addrs: vec![at(50163), SocketAddr::from(([10, 0, 0, 5], 50163))], key: [3; 32] };
        let held = remembered_places(&[both.clone(), temporary.clone()], Some(&usual), &[]);
        assert_eq!(held, vec![both, temporary.clone()]);
        // Another key (the computer installed again): the places before are dropped.
        let new_key = place(50163, 4);
        assert_eq!(remembered_places(&held, Some(&new_key), std::slice::from_ref(&usual)), vec![new_key]);
        // Through the server: forgotten.
        assert_eq!(remembered_places(&held, None, &[usual]), Vec::new());
    }

    /// Every place remembered is dialed at once: the temporary port of an agent
    /// gone does not answer, the usual one does, without waiting for a search.
    #[tokio::test]
    async fn every_place_remembered_is_dialed_at_once() {
        let (agent_id, viewer_id) = (identity("agent-remembered"), identity("viewer-remembered"));
        let key = *agent_id.public_key();
        let (port, agent_side) = agent(agent_id, "k7m2xq9d");
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let temporary = LanPeer { addrs: vec![silent.local_addr().unwrap()], key };
        let usual = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let path =
            std::env::temp_dir().join(format!("nuvira-lanfast-{}-none/viewer.key", std::process::id()));
        let lan = LanTry::new(
            Some(&SERVER),
            ID,
            Some("k7m2xq9d"),
            &path,
            vec![temporary, usual.clone()],
            Default::default(),
        );
        let started = std::time::Instant::now();
        // The searches find nothing (and take their time).
        let (conn, _, _, info) = lan
            .fast(viewer_id, |wait| async move {
                tokio::time::sleep(wait).await;
                Vec::new()
            })
            .await
            .unwrap();
        // Found only by the remembered places: the searches find nothing.
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(info.lan, Some(usual));
        assert!(info.lan_announced.is_empty());
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), Some(0));
    }

    /// The next connection that gets through its handshake: an attempt the
    /// viewer dropped meanwhile (another one at the same place was answered
    /// first) fails at the agent, as the agent's own accept loop logs it.
    async fn accepted(endpoint: &quinn::Endpoint) -> quinn::Connection {
        loop {
            if let Ok(conn) = endpoint.accept().await.unwrap().await {
                return conn;
            }
        }
    }

    /// A computer on the local network: `secret` accepted, on its own port.
    fn agent(
        identity: Arc<nuvira_transport::identity::Identity>,
        secret: &str,
    ) -> (u16, tokio::task::JoinHandle<Option<usize>>) {
        use nuvira_transport::lan;
        let endpoint = lan::listener(&identity).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let secret = secret.to_string();
        let task = tokio::spawn(async move {
            let conn = accepted(&endpoint).await;
            let (send, recv) = conn.accept_bi().await.unwrap();
            let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
            lan::receive_hello(&mut rx).await.unwrap();
            let secrets = [lan::AgentSecret::Plain(secret)];
            let proved = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await.unwrap();
            let verdict = proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".to_string());
            lan::send_result(&mut tx, verdict).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            proved
        });
        (port, task)
    }

    /// A device announcing the computer's ID on its own key, answering every
    /// connection with `secret` (it may know a password shared with the
    /// computer) and counting the connections it got.
    fn impostor(
        identity: Arc<nuvira_transport::identity::Identity>,
        secret: &str,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>, tokio::task::JoinHandle<()>) {
        use nuvira_transport::lan;
        let endpoint = lan::listener(&identity).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let contacted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (seen, secret) = (contacted.clone(), secret.to_string());
        let task = tokio::spawn(async move {
            loop {
                let conn = accepted(&endpoint).await;
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let secret = secret.clone();
                tokio::spawn(async move {
                    let Ok((send, recv)) = conn.accept_bi().await else { return };
                    let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
                    if lan::receive_hello(&mut rx).await.is_err() {
                        return;
                    }
                    let secrets = [lan::AgentSecret::Plain(secret)];
                    let Ok(proved) = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await else {
                        return;
                    };
                    let verdict = proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".to_string());
                    let _ = lan::send_result(&mut tx, verdict).await;
                    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                });
            }
        });
        (port, contacted, task)
    }

    /// The key the window last reached the computer with is preferred: while a
    /// place with it is announced, places of other keys are not used; when none
    /// is, every place as before; a window that knows no key takes every place.
    #[test]
    fn the_known_key_is_preferred() {
        let (real, other) = ([3; 32], [4; 32]);
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5001))], key: real };
        let lan = lan_try("secret", Some(place));
        let both = [found(5000, &other), found(5001, &real)];
        let keys = |peers: Vec<LanPeer>| peers.into_iter().map(|p| p.key).collect::<Vec<_>>();
        assert_eq!(keys(lan.peers_of(&both, &lan.credentials)), vec![real]);
        assert_eq!(keys(lan.peers_of(&both[..1], &lan.credentials)), vec![other], "only another key");
        let fresh = lan_try("secret", None);
        assert_eq!(keys(fresh.peers_of(&both, &fresh.credentials)), vec![other, real]);
    }

    /// Review of cbf151e, finding 4: a device announcing the computer's ID with
    /// its own key and knowing the password (one shared with the computer) is
    /// announced next to the computer. The window that reached the computer
    /// before dials only the computer's key and gets the computer; the other
    /// device is never contacted. With only the other device announced, it is
    /// dialed as before (its key may be the computer's new one).
    #[tokio::test]
    async fn the_known_key_wins_over_an_impostor_announced_too() {
        let (agent_id, fake_id, viewer_id) = (identity("agent11"), identity("fake11"), identity("viewer11"));
        let key = *agent_id.public_key();
        let fake_key = *fake_id.public_key();
        let (port, agent_side) = agent(agent_id, "k7m2xq9d");
        let (fake_port, contacted, fake_side) = impostor(fake_id, "k7m2xq9d");
        // The window reached the computer before (through the server: its key known).
        let state = LanResume { agent_key: Some(key), password_refused: false };
        let mut lan = lan_try_in("k7m2xq9d", None, Arc::new(Mutex::new(state)));
        let records = vec![found(fake_port, &fake_key), found(port, &key)];
        lan.search = Some(tokio::spawn(async move { records }));
        let (conn, _, _, info) = lan.connect(&viewer_id, None).await.unwrap().unwrap();
        assert_eq!(info.agent_key, Some(key));
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), Some(0));
        // Reconnecting where it was reached, the other device found by a search.
        let (port, agent_side) = agent(identity("agent11"), "k7m2xq9d");
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let password = format!(
            "{}{}
k7m2xq9d",
            crate::RESUME_TOKEN,
            "e5".repeat(32)
        );
        let lan = lan_try(&password, Some(place));
        let records = vec![found(fake_port, &fake_key), found(port, &key)];
        let (conn, _, _, info) = lan
            .fast(viewer_id.clone(), move |_| {
                let records = records.clone();
                async move { records }
            })
            .await
            .unwrap();
        assert_eq!(info.agent_key, Some(key));
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), Some(0));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(contacted.load(std::sync::atomic::Ordering::Relaxed), 0, "never contacted");
        // Only the other device announced: dialed as before.
        let state = LanResume { agent_key: Some(key), password_refused: false };
        let mut lan = lan_try_in("k7m2xq9d", None, Arc::new(Mutex::new(state)));
        let records = vec![found(fake_port, &fake_key)];
        lan.search = Some(tokio::spawn(async move { records }));
        let (conn, _, _, info) = lan.connect(&viewer_id, None).await.unwrap().unwrap();
        assert_eq!(info.agent_key, Some(fake_key));
        conn.close(0u32.into(), b"done");
        assert_eq!(contacted.load(std::sync::atomic::Ordering::Relaxed), 1);
        fake_side.abort();
    }

    /// Review of cbf151e, finding 1: reconnecting with a token and a password,
    /// a device with another key refuses (it does not know the password): the
    /// window keeps its password for the computer (`password_refused` is set
    /// only by the key of the session lost), and the place of the other key is
    /// not dialed again.
    #[tokio::test]
    async fn a_refusal_by_another_key_keeps_the_password() {
        let (fake_id, viewer_id) = (identity("fake12"), identity("viewer12"));
        let fake_key = *fake_id.public_key();
        let (fake_port, contacted, fake_side) = impostor(fake_id, "not-the-password");
        let password = format!(
            "{}{}
k7m2xq9d",
            crate::RESUME_TOKEN,
            "f6".repeat(32)
        );
        // The computer of the session lost (key 7s) is not announced.
        let memory = LanMemory::default();
        *memory.2.lock().unwrap() = LanResume { agent_key: Some([7; 32]), password_refused: false };
        let mut lan = lan_try_in(&password, None, memory.2.clone());
        let records = vec![found(fake_port, &fake_key)];
        lan.search = Some(tokio::spawn(async move { records }));
        let e = lan.connect(&viewer_id, None).await.unwrap().err().expect("refused");
        assert!(decisive(&e), "{e:#}");
        assert!(!memory.2.lock().unwrap().password_refused, "kept for the computer");
        // The same in `fast`, where the window knows no key of the session lost
        // (the place of another key is left after its refusal, once, and the
        // password is kept; before, any refusal set it).
        let memory = LanMemory::default();
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], fake_port))], key: fake_key };
        let lan = lan_try_in(&password, Some(place), memory.2.clone());
        assert!(lan.first() && lan.credentials.resume.is_none());
        let before = contacted.load(std::sync::atomic::Ordering::Relaxed);
        assert!(lan.fast(viewer_id, |_| async { Vec::new() }).await.is_err());
        assert_eq!(contacted.load(std::sync::atomic::Ordering::Relaxed) - before, 1, "dialed once");
        assert!(!memory.2.lock().unwrap().password_refused, "kept for the computer");
        fake_side.abort();
    }

    /// Review of cbf151e, finding 2: after the switch to the token alone, places
    /// of another key found by the searches are not added (nothing to prove
    /// there): no attempts every LAN_RETRY at them.
    #[test]
    fn after_the_switch_to_the_token_other_keys_are_not_added() {
        let (key, other) = ([3; 32], [4; 32]);
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5000))], key };
        let password = format!(
            "{}abc
secret",
            crate::RESUME_TOKEN
        );
        let lan = lan_try(&password, Some(place));
        let records = [found(5001, &other)];
        assert_eq!(lan.peers_of(&records, &lan.credentials).len(), 1, "with the password");
        let token_only = lan.credentials.token_only();
        assert!(lan.peers_of(&records, &token_only).is_empty(), "the token alone");
    }

    /// The agent that took over after a sign-in listens on another port: the old
    /// place does not answer, the search finds the new one at once, and the
    /// password after the reconnection token is the one proven.
    #[tokio::test]
    async fn a_reconnection_finds_the_computer_where_it_moved() {
        let (agent_id, viewer_id) = (identity("agent"), identity("viewer"));
        let key = *agent_id.public_key();
        let (port, agent_side) = agent(agent_id, "k7m2xq9d");
        // The old place: a socket that never answers.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let old = LanPeer { addrs: vec![silent.local_addr().unwrap()], key };
        let password = format!("{}abc\nk7m2xq9d", crate::RESUME_TOKEN);
        let lan = lan_try(&password, Some(old));
        assert!(lan.first());
        let announced = found(port, &key);
        let started = std::time::Instant::now();
        let (conn, direct, _, info) = lan
            .fast(viewer_id, move |_| {
                let announced = announced.clone();
                async move { vec![announced] }
            })
            .await
            .unwrap();
        assert!(direct);
        assert_eq!(info.path, "lan");
        assert_eq!(info.lan.unwrap().addrs, vec![SocketAddr::from(([127, 0, 0, 1], port))]);
        let announced: Vec<Vec<SocketAddr>> = info.lan_announced.into_iter().map(|p| p.addrs).collect();
        assert_eq!(announced, vec![vec![SocketAddr::from(([127, 0, 0, 1], port))]]);
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), Some(0));
    }

    /// After a sign-out the next agent has another temporary password: the
    /// window back with the token of its lost session proves the token's secret
    /// (it says it holds one, `LanHello.resume`) and gets in on the local
    /// network; the session then presents the token (`Auth.resume`).
    #[tokio::test]
    async fn a_reconnection_proves_its_token_where_the_password_changed() {
        use nuvira_transport::lan;
        let (agent_id, viewer_id) = (identity("agent8"), identity("viewer8"));
        let key = *agent_id.public_key();
        let token = "c3".repeat(32);
        let endpoint = lan::listener(&agent_id).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let secret = lan::resume_secret_of_token(&token);
        let agent_side = tokio::spawn(async move {
            let conn = accepted(&endpoint).await;
            let (send, recv) = conn.accept_bi().await.unwrap();
            let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
            let hello = lan::receive_hello(&mut rx).await.unwrap();
            let mut secrets = vec![lan::AgentSecret::Plain("new-temp-2".into())];
            if hello.resume {
                secrets.push(lan::AgentSecret::Resume(secret));
            }
            let proved = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await.unwrap();
            let verdict = proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".to_string());
            lan::send_result(&mut tx, verdict).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            (hello.resume, proved)
        });
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let password = format!("{}{token}\nold-temp-1", crate::RESUME_TOKEN);
        let lan = lan_try(&password, Some(place));
        let (conn, direct, _, _) = lan.fast(viewer_id, |_| async { Vec::new() }).await.unwrap();
        assert!(direct);
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), (true, Some(1)));
    }

    /// The token alone (no password: a session let in with a support ticket)
    /// is proven only to the device key of the session lost: a device that
    /// announces the computer's ID with another key is not dialed, a window
    /// that does not know that key does not use the token on the local network,
    /// and with a password every place counts as before (review of 2026-12-18,
    /// finding 1).
    #[test]
    fn the_token_alone_only_to_the_key_of_the_session_lost() {
        let (key, other) = ([3; 32], [4; 32]);
        let peer = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5000))], key };
        let alone = format!("{}abc\n", crate::RESUME_TOKEN);
        let lan = lan_try(&alone, Some(peer.clone()));
        assert!(lan.peer_of(&found(5000, &key), &lan.credentials).is_some());
        assert_eq!(lan.peer_of(&found(5001, &other), &lan.credentials), None, "another key");
        let elsewhere = LanPeer { key: other, ..peer.clone() };
        assert_eq!(
            lan.credentials.resume_for(&peer),
            Some(nuvira_transport::lan::resume_secret_of_token("abc"))
        );
        assert_eq!(lan.credentials.resume_for(&elsewhere), None);
        // The session lost was elsewhere (another key): not even the place remembered.
        let state = LanResume { agent_key: Some(other), password_refused: false };
        let lan = lan_try_in(&alone, Some(peer.clone()), Arc::new(Mutex::new(state)));
        assert!(!lan.first());
        // The key not known: the token is not used on the local network.
        let lan = lan_try_in(&alone, Some(peer.clone()), Default::default());
        assert!(!lan.first() && !lan.usable());
        // With a password: any place, the token only to its key.
        let with = format!("{}abc\nsecret", crate::RESUME_TOKEN);
        let lan = lan_try(&with, Some(peer.clone()));
        assert!(lan.peer_of(&found(5001, &other), &lan.credentials).is_some());
        assert_eq!(lan.credentials.resume_for(&elsewhere), None);
    }

    /// A device on the local network announcing the computer with its own key
    /// offers the empty password to a window holding only a token: the window
    /// does not dial it (another key), and where it did (the key of the session
    /// lost, but no token's secret offered) it leaves before its proof, so the
    /// device proves nothing (finding 1: "" was the SPAKE2 input, and the whole
    /// session ran against the impostor).
    #[tokio::test]
    async fn an_impostor_offering_the_empty_password_is_not_used() {
        use nuvira_transport::lan;
        let (impostor, viewer) = (identity("impostor9"), identity("viewer9"));
        let key = *impostor.public_key();
        let endpoint = lan::listener(&impostor).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let proved = Arc::new(Mutex::new(Vec::new()));
        let seen = proved.clone();
        let fake = tokio::spawn(async move {
            loop {
                let conn = accepted(&endpoint).await;
                let seen = seen.clone();
                tokio::spawn(async move {
                    let (send, recv) = conn.accept_bi().await.unwrap();
                    let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
                    let _ = lan::receive_hello(&mut rx).await.unwrap();
                    let secrets = [lan::AgentSecret::Plain(String::new())];
                    let result = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await;
                    seen.lock().unwrap().push(result.ok());
                    let _ = lan::send_result(&mut tx, Ok(())).await;
                });
            }
        });
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let alone = format!("{}{}\n", crate::RESUME_TOKEN, "ab".repeat(32));
        // The session lost was on another key: not dialed at all.
        let state = LanResume { agent_key: Some([5; 32]), password_refused: false };
        let lan = lan_try_in(&alone, Some(place.clone()), Arc::new(Mutex::new(state)));
        assert!(lan.fast(viewer.clone(), |_| async { Vec::new() }).await.is_err());
        assert!(proved.lock().unwrap().is_empty(), "not dialed");
        // On the same key (as if it were): left before the proof, nothing proven.
        let credentials = Arc::new(lan_try(&alone, Some(place.clone())).credentials.as_ref().token_only());
        let dial = Dial { identity: viewer.clone(), dialer: None, answered: None, heard: None };
        let refused = direct(dial, credentials, place).await.err().expect("not connected");
        assert!(refused.downcast_ref::<Denied>().is_some_and(|d| d.0 == lan::NOTHING_TO_PROVE));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(*proved.lock().unwrap(), vec![None], "the viewer left before its proof");
        fake.abort();
    }

    /// Reconnecting with a token and a password the computer no longer takes
    /// (an agent of 0.99.17, one on Linux or macOS after a sign-out, a token
    /// expired): the password is tried once on the local network, then only the
    /// token, which an agent without it never counts; also in the next attempts
    /// of the window, until a connection opens (finding 2: 2 minutes of retries
    /// locked the window's key and used up the computer's budget).
    #[tokio::test]
    async fn a_refused_password_is_tried_once_while_reconnecting() {
        use nuvira_transport::lan;
        let (agent_id, viewer_id) = (identity("agent10"), identity("viewer10"));
        let key = *agent_id.public_key();
        let endpoint = lan::listener(&agent_id).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        // Exchanges with a proof (a wrong password to count), and ones left before.
        let counted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let left = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (c, l) = (counted.clone(), left.clone());
        let agent_side = tokio::spawn(async move {
            loop {
                let conn = accepted(&endpoint).await;
                let (c, l) = (c.clone(), l.clone());
                tokio::spawn(async move {
                    let (send, recv) = conn.accept_bi().await.unwrap();
                    let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
                    // As an agent of 0.99.17: the flags are not read.
                    let _ = lan::receive_hello(&mut rx).await.unwrap();
                    let secrets = [lan::AgentSecret::Plain("new-temp-2".into())];
                    match lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await {
                        Ok(_) => {
                            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let _ = lan::send_result(&mut tx, Err("@agent.wrong_password".into())).await;
                            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                        }
                        Err(_) => {
                            l.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let password = format!("{}{}\nold-temp-1", crate::RESUME_TOKEN, "d4".repeat(32));
        let memory = LanMemory::default();
        *memory.2.lock().unwrap() = LanResume { agent_key: Some(key), password_refused: false };
        let lan = lan_try_in(&password, Some(place.clone()), memory.2.clone());
        assert!(lan.fast(viewer_id.clone(), |_| async { Vec::new() }).await.is_err());
        assert_eq!(counted.load(std::sync::atomic::Ordering::Relaxed), 1, "the password once");
        assert!(left.load(std::sync::atomic::Ordering::Relaxed) >= 1, "then the token alone");
        assert!(memory.2.lock().unwrap().password_refused);
        // The window's next attempt: the token alone from the start.
        let lan = lan_try_in(&password, Some(place.clone()), memory.2.clone());
        assert!(lan.credentials.password.is_empty() && lan.first());
        assert!(lan.fast(viewer_id, |_| async { Vec::new() }).await.is_err());
        assert_eq!(counted.load(std::sync::atomic::Ordering::Relaxed), 1);
        // A connection opened: the password counts again.
        memory.remember(Some(&place), &[], Some(key));
        assert!(!memory.2.lock().unwrap().password_refused);
        assert!(!lan_try_in(&password, Some(place), memory.2.clone()).credentials.password.is_empty());
        agent_side.abort();
    }

    /// Domain finding A (2026-12-18): reconnecting after the 2 minutes, with a
    /// temporary password changed meanwhile. The agent checks the password
    /// (its token expired) and counts it wrong once; the window then offers the
    /// token alone, which the agent refuses as expired without counting; that
    /// ends the reconnection at once with the agent's reason (no more dialing,
    /// no server), also at the window's next attempt.
    #[tokio::test]
    async fn an_expired_token_and_a_changed_password_end_it_at_once() {
        use nuvira_transport::lan;
        let (agent_id, viewer_id) = (identity("agent11"), identity("viewer11"));
        let key = *agent_id.public_key();
        let endpoint = lan::listener(&agent_id).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let counted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let expired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (c, x) = (counted.clone(), expired.clone());
        // As the agent's `local_session`: no session kept for this key.
        let agent_side = tokio::spawn(async move {
            loop {
                let conn = accepted(&endpoint).await;
                let (c, x) = (c.clone(), x.clone());
                tokio::spawn(async move {
                    let Ok((send, recv)) = conn.accept_bi().await else { return };
                    let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
                    let Ok(hello) = lan::receive_hello(&mut rx).await else { return };
                    if hello.resume && hello.no_password {
                        x.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let _ = lan::send_result(&mut tx, Err(RECONNECT_EXPIRED.into())).await;
                    } else {
                        let secrets = [lan::AgentSecret::Plain("new-temp-2".into())];
                        if let Ok(proved) = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await {
                            assert!(proved.is_none());
                            c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let _ = lan::send_result(&mut tx, Err("@agent.wrong_password".into())).await;
                        }
                    }
                    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                });
            }
        });
        let place = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let password = format!("{}{}\nold-temp-1", crate::RESUME_TOKEN, "e5".repeat(32));
        let memory = LanMemory::default();
        *memory.2.lock().unwrap() = LanResume { agent_key: Some(key), password_refused: false };
        let lan = lan_try_in(&password, Some(place.clone()), memory.2.clone());
        let started = std::time::Instant::now();
        let Err(e) = lan.fast(viewer_id.clone(), |_| async { Vec::new() }).await else { panic!("connected") };
        assert!(started.elapsed() < Duration::from_secs(2), "at once: {:?}", started.elapsed());
        assert_eq!(e.downcast_ref::<Denied>().map(|d| d.0.as_str()), Some(RECONNECT_EXPIRED), "{e:#}");
        assert!(lan.ends_it(&e));
        // The server's error loses to it.
        assert!(lan.worse(e, anyhow::anyhow!("server")).downcast_ref::<Denied>().is_some());
        assert_eq!(counted.load(std::sync::atomic::Ordering::Relaxed), 1, "one wrong password");
        assert_eq!(expired.load(std::sync::atomic::Ordering::Relaxed), 1, "the token alone once");
        // The window's next attempt (if any): the token alone, ended the same way.
        let lan = lan_try_in(&password, Some(place), memory.2.clone());
        assert!(lan.credentials.password.is_empty());
        let Err(e) = lan.fast(viewer_id, |_| async { Vec::new() }).await else { panic!("connected") };
        assert!(lan.ends_it(&e));
        assert_eq!(counted.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(expired.load(std::sync::atomic::Ordering::Relaxed), 2);
        // A window that never had its password refused (token alone from the
        // start, a support ticket) is not ended by it: the next agent may
        // still take its token.
        let memory = LanMemory::default();
        *memory.2.lock().unwrap() = LanResume { agent_key: Some(key), password_refused: false };
        let lan = lan_try_in(&password, None, memory.2.clone());
        assert!(!lan.ends_it(&anyhow::Error::from(Denied(RECONNECT_EXPIRED.into()))));
        agent_side.abort();
    }

    /// The agent leaving there answers busy (or restarting) a moment, then the
    /// next one takes the connection at the same place: tried again, not shown.
    #[tokio::test]
    async fn a_busy_refusal_while_reconnecting_is_tried_again() {
        use nuvira_transport::lan;
        let (agent_id, viewer_id) = (identity("agent3"), identity("viewer3"));
        let key = *agent_id.public_key();
        let endpoint = lan::listener(&agent_id).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let agent_side = tokio::spawn(async move {
            let mut refusals = 0;
            loop {
                let conn = accepted(&endpoint).await;
                let (send, recv) = conn.accept_bi().await.unwrap();
                let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
                lan::receive_hello(&mut rx).await.unwrap();
                if refusals < 2 {
                    refusals += 1;
                    let busy = if refusals == 1 { "@agent.busy" } else { "@agent.restarting" };
                    lan::send_result(&mut tx, Err(busy.into())).await.unwrap();
                    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                    continue;
                }
                let secrets = [lan::AgentSecret::Plain("k7m2xq9d".into())];
                let proved = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await.unwrap();
                lan::send_result(&mut tx, proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".into()))
                    .await
                    .unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                return refusals;
            }
        });
        let here = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let lan = lan_try("k7m2xq9d", Some(here));
        let started = std::time::Instant::now();
        let (conn, _, _, info) = lan.fast(viewer_id, |_| async { Vec::new() }).await.unwrap();
        assert_eq!(info.path, "lan");
        // Two refusals and 0.25 s after each, well before the end of the attempt.
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), 2);
    }

    /// Its own session there is still closing: on a fresh window (no place
    /// remembered) the refusal is no denial and reads as the closing session,
    /// so the window waits and asks again (`Rejoin::Closing`); while
    /// reconnecting it is tried again at once.
    #[tokio::test]
    async fn its_own_closing_session_is_asked_again() {
        use nuvira_transport::lan;
        let (agent_id, viewer_id) = (identity("agent7"), identity("viewer7"));
        let key = *agent_id.public_key();
        let endpoint = lan::listener(&agent_id).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        let agent_side = tokio::spawn(async move {
            let mut refusals = 0;
            loop {
                let conn = accepted(&endpoint).await;
                let (send, recv) = conn.accept_bi().await.unwrap();
                let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
                lan::receive_hello(&mut rx).await.unwrap();
                if refusals < 2 {
                    refusals += 1;
                    lan::send_result(&mut tx, Err(PREVIOUS_CLOSING.into())).await.unwrap();
                    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                    continue;
                }
                let secrets = [lan::AgentSecret::Plain("k7m2xq9d".into())];
                let proved = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await.unwrap();
                lan::send_result(&mut tx, proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".into()))
                    .await
                    .unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                return refusals;
            }
        });
        // A fresh window: found by the search.
        let mut lan = lan_try("k7m2xq9d", None);
        let announced = found(port, &key);
        lan.search = Some(tokio::spawn(async move { vec![announced] }));
        let e = lan.connect(&viewer_id, None).await.unwrap().err().unwrap();
        assert!(e.downcast_ref::<Denied>().is_none(), "{e:#}");
        assert_eq!(crate::Rejoin::of_reason(&format!("{e:#}")), Some(crate::Rejoin::Closing));
        // Reconnecting there: asked again at once.
        let here = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let lan = lan_try("k7m2xq9d", Some(here));
        let (conn, _, _, info) = lan.fast(viewer_id, |_| async { Vec::new() }).await.unwrap();
        assert_eq!(info.path, "lan");
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), 2);
    }

    /// The next agent starts listening where the one before did a moment after
    /// the window tried there: tried again, found there without any search, and
    /// only the last attempts reach it.
    #[tokio::test]
    async fn the_place_is_tried_again_until_the_next_agent_listens_there() {
        use nuvira_transport::lan;
        let (agent_id, viewer_id) = (identity("agent4"), identity("viewer4"));
        let key = *agent_id.public_key();
        // A free port, nobody listening on it for now.
        let port = {
            let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            probe.local_addr().unwrap().port()
        };
        let agent_side = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let endpoint = lan::listener_on(&agent_id, port).unwrap();
            let conn = accepted(&endpoint).await;
            // Every other handshake that reaches the agent from now on.
            let others = tokio::spawn({
                let endpoint = endpoint.clone();
                async move {
                    let mut others = 0;
                    while tokio::time::timeout(Duration::from_millis(2500), endpoint.accept())
                        .await
                        .is_ok_and(|i| i.is_some())
                    {
                        others += 1;
                    }
                    others
                }
            });
            let (send, recv) = conn.accept_bi().await.unwrap();
            let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
            lan::receive_hello(&mut rx).await.unwrap();
            let secrets = [lan::AgentSecret::Plain("k7m2xq9d".into())];
            let proved = lan::agent_exchange(&conn, &mut tx, &mut rx, &secrets).await.unwrap();
            lan::send_result(&mut tx, proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".into()))
                .await
                .unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            others.await.unwrap()
        });
        let here = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let lan = lan_try("k7m2xq9d", Some(here));
        let started = std::time::Instant::now();
        let (conn, _, _, info) = lan.fast(viewer_id, |_| async { Vec::new() }).await.unwrap();
        assert_eq!(info.path, "lan");
        // Within a redial of the moment it listened, not QUIC's own 1 s, 2 s.
        assert!(started.elapsed() < Duration::from_millis(2700), "{:?}", started.elapsed());
        conn.close(0u32.into(), b"done");
        // Of the attempts sent while nobody listened there, only the ones still
        // under way reach it afterwards, and those dropped once one was answered
        // only with their close (an incoming connection that fails at once, at
        // most two for each): 2 here, 5 at times; before, every attempt went on
        // (2-9, typically 9, on the NUC's loopback).
        let others = agent_side.await.unwrap();
        assert!(others <= 2 * (LAN_LIVE - 1) + 1, "{others} more handshakes");
    }

    /// Searches go on one after the other until the end: an agent announced
    /// late in the attempt is still found in it.
    #[tokio::test]
    async fn an_agent_announced_late_is_found() {
        let (agent_id, viewer_id) = (identity("agent5"), identity("viewer5"));
        let key = *agent_id.public_key();
        let (port, agent_side) = agent(agent_id, "k7m2xq9d");
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let old = LanPeer { addrs: vec![silent.local_addr().unwrap()], key };
        let lan = lan_try("k7m2xq9d", Some(old));
        let started = std::time::Instant::now();
        let announced = found(port, &key);
        let (conn, _, _, _) = lan
            .fast(viewer_id, move |wait| {
                let announced = announced.clone();
                async move {
                    // Announced 3.6 s into the attempt: a search under way then
                    // sees it (and ends there, whatever the load of the tests).
                    let at = started + Duration::from_millis(3600);
                    tokio::time::sleep(wait.min(at.saturating_duration_since(std::time::Instant::now())))
                        .await;
                    match started.elapsed() >= Duration::from_millis(3600) {
                        true => vec![announced],
                        false => Vec::new(),
                    }
                }
            })
            .await
            .unwrap();
        assert!(started.elapsed() < LAN_FIRST_WAIT, "{:?}", started.elapsed());
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), Some(0));
    }

    /// When each place is tried: at once, again after 0.5 s without an answer
    /// (three at most under way, the oldest replaced at 2.5 s), not while an
    /// attempt the computer answered goes on (the others then dropped), 0.25 s
    /// after a failure for now, never after a wrong password, 10 times at most.
    #[test]
    fn when_a_place_is_tried() {
        let peer = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5000))], key: [3; 32] };
        let t0 = tokio::time::Instant::now();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let attempt = |started| {
            let abort = rt.spawn(std::future::pending::<()>()).abort_handle();
            Attempt { id: abort.id(), abort, heard: Default::default(), started, counted: true }
        };
        let mut place = Place::new(peer);
        assert!(place.due(t0), "at once");
        place.dialed(t0, attempt(t0));
        assert!(!place.due(t0 + LAN_RETRY));
        assert!(place.due(t0 + LAN_REDIAL), "no answer yet: another one");
        place.dialed(t0 + LAN_REDIAL, attempt(t0 + LAN_REDIAL));
        place.dialed(t0 + 2 * LAN_REDIAL, attempt(t0 + 2 * LAN_REDIAL));
        assert_eq!(
            place.next(t0 + 3 * LAN_REDIAL),
            Some(t0 + LAN_STALE),
            "three under way: the oldest stale first"
        );
        place.live[1].heard.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(place.next(t0 + LAN_REDIAL), None, "answered: waited for");
        place.drop_unheard_if_heard();
        assert_eq!(place.live.len(), 1, "the others dropped");
        assert!(place.live[0].heard());
        place.live.clear();
        place.dials = 1;
        place.failed = Some(t0 + Duration::from_millis(100));
        assert!(!place.due(t0 + Duration::from_millis(300)));
        assert!(place.due(t0 + Duration::from_millis(100) + LAN_RETRY), "failed for now");
        for _ in 1..LAN_MAX_DIALS {
            place.dialed(t0, attempt(t0));
        }
        assert_eq!(place.next(t0 + Duration::from_secs(9)), None, "enough");
        let mut refused = Place::new(place.peer.clone());
        refused.refused = true;
        assert!(!refused.due(t0));
    }

    /// After the agent there refused because it is leaving: dialed again every
    /// 150 ms for 2 s, also with three attempts under way (the oldest replaced,
    /// not held until it is 2.5 s old), outside the 10 silent dials and at most
    /// 16; attempts answered "not now" do not use up the 10 (at most 20).
    #[test]
    fn a_leaving_agent_is_dialed_again_at_once() {
        let peer = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], 5000))], key: [3; 32] };
        let t0 = tokio::time::Instant::now();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let attempt = |started| {
            let abort = rt.spawn(std::future::pending::<()>()).abort_handle();
            Attempt { id: abort.id(), abort, heard: Default::default(), started, counted: true }
        };
        let mut place = Place::new(peer.clone());
        place.dialed(t0, attempt(t0));
        let refused_at = t0 + Duration::from_millis(10);
        place.live.clear();
        place.failed = Some(refused_at);
        place.leaving = Some(refused_at);
        assert_eq!(place.next(refused_at), Some(t0 + LAN_LEAVING_REDIAL), "at once after the last attempt");
        let mut t = t0;
        for i in 1..=3 {
            t = t0 + LAN_LEAVING_REDIAL * i;
            place.dialed(t, attempt(t));
        }
        assert_eq!(place.live.len(), 3);
        assert_eq!(place.next(t), Some(t + LAN_LEAVING_REDIAL), "not held by the stale wait");
        assert_eq!((place.dials, place.leaving_dials), (1, 3), "outside the silent dials");
        assert!(place.live.iter().all(|a| !a.counted));
        // Over: the usual pace again.
        let after = refused_at + LAN_LEAVING_FAST;
        assert_eq!(place.next(after), Some((t + LAN_REDIAL).max(place.live[0].started + LAN_STALE)));
        // At most LAN_LEAVING_DIALS, even past the 10 silent ones.
        place.dials = LAN_MAX_DIALS;
        place.leaving = Some(t);
        assert!(place.next(t).is_some(), "fast past the 10");
        place.leaving_dials = LAN_LEAVING_DIALS;
        assert_eq!(place.next(t), None, "enough");

        // Answered "not now": the dial is given back.
        let mut place = Place::new(peer);
        for _ in 0..LAN_MAX_DIALS {
            place.dialed(t0, attempt(t0));
        }
        assert_eq!(place.next(t0), None, "10 silent dials");
        let answered = place.live.remove(0);
        place.refused_for_now(&answered);
        place.live.clear();
        assert_eq!(place.dials, LAN_MAX_DIALS - 1);
        assert!(place.next(t0).is_some(), "dialed again");
        place.for_now = LAN_FOR_NOW_DIALS;
        assert_eq!(place.next(t0), None, "at most 20 answered");
    }

    /// The technician ID shown in the app is the one kept from the last session on
    /// that server (no new registration); another server's is not taken for it.
    #[tokio::test]
    async fn the_technician_id_is_the_one_kept_for_the_server() {
        let dir = std::env::temp_dir().join(format!("nuvira-techid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let identity = dir.join("viewer.key");
        let fingerprint = [7u8; 32];
        let key = "07".repeat(32);
        keep_own_id(&identity, &fingerprint, "150626607");
        // An address nobody answers at (TEST-NET-1): a registration would not end in time.
        let server = "192.0.2.1:21616";
        let id =
            tokio::time::timeout(Duration::from_secs(2), technician_id_of(&identity, server, Some(&key)))
                .await
                .expect("kept, not asked again")
                .unwrap();
        assert_eq!(id, "150626607");
        let other = "08".repeat(32);
        let asked = tokio::time::timeout(
            Duration::from_millis(300),
            technician_id_of(&identity, server, Some(&other)),
        )
        .await;
        assert!(!matches!(asked, Ok(Ok(_))), "another server's ID is not this one's");
        let _ = std::fs::remove_file(own_id_path(&identity));
        let _ = std::fs::remove_file(&identity);
        let _ = std::fs::remove_dir(&dir);
    }

    /// The server's lists refused the viewer: final (no local network after it,
    /// no new attempt), said as the computer's own refusal.
    #[test]
    fn a_refusal_by_the_servers_lists_is_final() {
        assert!(server_decided(&Denied(NOT_ALLOWED.into()).into()));
        assert!(!server_decided(&Denied("@agent.wrong_password".into()).into()));
        assert!(!server_decided(&anyhow::anyhow!("nuvira-server closed the connection")));
        assert_eq!(
            Denied(NOT_ALLOWED.into()).to_string(),
            nuvira_i18n::tf("viewer.access_denied", &[("reason", &nuvira_i18n::message(NOT_ALLOWED))])
        );
    }

    /// The refusals the agent answers "not now" are told apart from a wrong
    /// password and from silence.
    #[test]
    fn refusals_for_now() {
        assert!(answered(&Denied("@agent.busy".into()).into()));
        assert!(answered(&ForNow("closing".into()).into()));
        assert!(leaving(&Denied("@agent.restarting".into()).into()));
        assert!(!answered(&Denied("@agent.wrong_password".into()).into()));
        assert!(!answered(&anyhow::anyhow!("the computer did not answer on the local network")));
        let server = || anyhow::anyhow!("WebSocket connection to ws://127.0.0.1:21970/nuvira: refused");
        let silent = || anyhow::anyhow!("the computer did not answer on the local network in time");
        assert!(shown_after_server_failed(false, server(), silent()).to_string().starts_with("WebSocket"));
        assert!(shown_after_server_failed(true, server(), silent()).to_string().starts_with("WebSocket"));
        let refused = || anyhow::Error::from(Denied("@agent.wrong_password".into()));
        assert!(shown_after_server_failed(false, server(), refused()).downcast_ref::<Denied>().is_some());
        assert!(shown_after_server_failed(true, server(), refused()).to_string().starts_with("WebSocket"));
        assert!(lan_answered(&Denied("@agent.wrong_password".into()).into()));
        assert!(lan_answered(&Denied("@agent.busy".into()).into()));
        assert!(!lan_answered(&anyhow::anyhow!("the computer did not answer on the local network")));
        assert!(!lan_answered(&anyhow::anyhow!(
            "the computer did not answer on the local network within 5 s"
        )));
        assert_eq!(ForNow("text".into()).to_string(), "text", "the text as before");
    }

    #[test]
    fn the_reopen_mark_is_taken_off() {
        assert_eq!(split_reopen(None), (false, None));
        assert_eq!(split_reopen(Some("pw".into())), (false, Some("pw".into())));
        assert_eq!(split_reopen(Some(format!("{}pw", crate::REOPEN))), (true, Some("pw".into())));
        assert_eq!(split_reopen(Some(crate::REOPEN.into())), (true, None));
        let token = format!("{}{}abc\npw", crate::REOPEN, crate::RESUME_TOKEN);
        assert_eq!(split_reopen(Some(token)), (true, Some(format!("{}abc\npw", crate::RESUME_TOKEN))));
    }

    /// Where it was, with a password it no longer takes: refused, and said so.
    #[tokio::test]
    async fn a_refusal_on_the_local_network_is_kept() {
        let (agent_id, viewer_id) = (identity("agent2"), identity("viewer2"));
        let key = *agent_id.public_key();
        let (port, agent_side) = agent(agent_id, "k7m2xq9d");
        let here = LanPeer { addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))], key };
        let lan = lan_try("another1", Some(here));
        let e = lan.fast(viewer_id, |_| async { Vec::new() }).await.err().unwrap();
        assert_eq!(e.downcast_ref::<Denied>().map(|d| d.0.as_str()), Some("@viewer.lan_refused"));
        assert_eq!(agent_side.await.unwrap(), None);
    }

    /// A fresh connection on the local network: records of agents gone (a port
    /// nobody listens on) come before the live one; every place is dialed at
    /// once and the live one connects at once, not after 5 s.
    #[tokio::test]
    async fn every_place_announced_is_dialed_at_once() {
        let (agent_id, viewer_id) = (identity("agent6"), identity("viewer6"));
        let key = *agent_id.public_key();
        let (port, agent_side) = agent(agent_id, "k7m2xq9d");
        let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        let mut lan = lan_try("k7m2xq9d", None);
        let records = vec![found(dead_port, &key), found(port, &key), found(dead_port, &key)];
        assert_eq!(lan.peers_of(&records, &lan.credentials).len(), 2, "each place once");
        lan.search = Some(tokio::spawn(async move { records }));
        let started = std::time::Instant::now();
        let (conn, _, _, info) = lan.connect(&viewer_id, None).await.unwrap().unwrap();
        assert_eq!(info.lan.unwrap().addrs, vec![SocketAddr::from(([127, 0, 0, 1], port))]);
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap(), Some(0));
        // Only dead places, with a limit: given up at the limit.
        let mut lan = lan_try("k7m2xq9d", None);
        let records = vec![found(dead_port, &key)];
        lan.search = Some(tokio::spawn(async move { records }));
        let started = std::time::Instant::now();
        let r = lan.connect(&identity("viewer6b"), Some(Duration::from_millis(400))).await.unwrap();
        assert!(r.is_err());
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        // Not announced: nothing to try.
        let mut lan = lan_try("k7m2xq9d", None);
        lan.search = Some(tokio::spawn(async { Vec::new() }));
        assert!(lan.connect(&identity("viewer6c"), None).await.is_none());
    }

    /// An announcement of the place already tried, with its addresses in another
    /// order or one more, is the same place; another port is another place.
    #[test]
    fn the_same_place_announced_again() {
        let a = |port| SocketAddr::from(([192, 168, 1, 20], port));
        let b = |port| SocketAddr::from(([10, 0, 0, 7], port));
        let mut here = LanPeer { addrs: vec![a(5000)], key: [3; 32] };
        let again = LanPeer { addrs: vec![b(5000), a(5000)], key: [3; 32] };
        assert!(here.same_place(&again));
        here.add_addrs(&again);
        assert_eq!(here.addrs, vec![a(5000), b(5000)]);
        assert!(!here.same_place(&LanPeer { addrs: vec![a(5001)], key: [3; 32] }), "another port");
        assert!(!here.same_place(&LanPeer { addrs: vec![a(5000)], key: [4; 32] }), "another key");
    }

    /// While the window has just started waiting to connect again, the server is
    /// not held back by the local network; later it is, as before.
    #[test]
    fn the_local_network_is_brief_while_rejoining() {
        let memory = LanMemory::default();
        assert!(!memory.rejoining_lately());
        memory.clone().rejoining(Some(std::time::Instant::now()));
        assert!(memory.rejoining_lately());
        let long_ago =
            std::time::Instant::now().checked_sub(LAN_BRIEF_WHILE_REJOINING + Duration::from_secs(1));
        memory.rejoining(long_ago);
        assert!(long_ago.is_none() || !memory.rejoining_lately());
    }
}
