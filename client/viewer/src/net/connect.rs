//! From the start of a session to its channels: the connection to the agent (direct or
//! through nuvira-server), the handshake (password, confirmation, two-factor code) and
//! how the connection is closed.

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
            let info = PathInfo { path: "direct", session_id: None, credentials: None };
            Ok((nuvira_transport::connect(addr, fingerprint).await?, true, None, info))
        }
        Target::Server { server, server_name, server_key, transport, server_ws, device_id, identity } => {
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
            let expected = server_key.or_else(|| signal::known_server::get(&server_name));
            let reconnecting = password.is_some_and(|p| p.starts_with(crate::RESUME_TOKEN));
            // The computer may also be announced on the local network: reached there
            // directly when the server does not answer (docs/49-lan-discovery.md).
            let mut lan = LanTry::start(expected.as_ref(), &device_id, password, &identity_path);
            let via_server = async {
                let name = nuvira_transport::device_name();
                // The viewer receives no connections: several session windows can coexist.
                let device = signal::DeviceInfo { name: &name, reachable: false, alias: None };
                let ws_url =
                    server_ws.unwrap_or_else(|| nuvira_transport::ws::default_url(&server_name, server));
                let mut sig =
                    signal::connect_auto(server, &ws_url, transport, expected, &identity, &device).await?;
                if let nuvira_transport::ServerTransport::WebSocket(url) = &sig.transport {
                    info!("connected to nuvira-server through the WebSocket {url}");
                }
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
                            Some(server_message::Msg::Route(r)) if r.role() == Role::Viewer => break anyhow::Ok(r),
                            Some(server_message::Msg::Error(e)) => bail!("{}", nuvira_i18n::message(&e.message)),
                            Some(_) => {}
                            None => bail!("nuvira-server closed the connection"),
                        }
                    }
                };
                // Reconnecting after a network loss: the server may still hold the
                // agent's old connection (dead with the network) and hand it the
                // request, which nobody answers (a server answers that only after
                // 60 s): asked again instead. A live agent answers in a moment.
                let route = match reconnecting {
                    true => tokio::time::timeout(RECONNECT_ROUTE_WAIT, wait_route)
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("{}", nuvira_i18n::message("@agent.no_answer"))))?,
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
                };
                anyhow::Ok((conn, path == p2p::Path::Direct, upload, info))
            };
            tokio::pin!(via_server);
            let early = tokio::select! {
                r = &mut via_server => Some(r),
                () = tokio::time::sleep(LAN_AFTER) => None,
            };
            match early {
                Some(Ok(done)) => Ok(done),
                // The server failed: the local network, if the computer is there.
                Some(Err(e)) => lan.connect(&identity).await.unwrap_or(Err(e)),
                // No answer from the server yet: the local network if the computer is
                // there, otherwise the server is waited for.
                None => match lan.connect(&identity).await {
                    Some(r) => r,
                    None => via_server.await,
                },
            }
        }
    }
}

/// Reconnecting after a network loss: how long the route is waited for before
/// asking again (see `open_connection`).
const RECONNECT_ROUTE_WAIT: Duration = Duration::from_secs(10);

/// Without an answer from the server within this time, a computer announced on
/// the local network is reached directly.
const LAN_AFTER: Duration = Duration::from_secs(5);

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

/// The search on the local network, started together with the connection to the
/// server.
struct LanTry {
    search: Option<tokio::task::JoinHandle<Vec<nuvira_discovery::Found>>>,
    tag: String,
    device_id: String,
    password: String,
    own_id: String,
}

impl LanTry {
    fn start(
        expected: Option<&nuvira_transport::Fingerprint>,
        device_id: &str,
        password: Option<&str>,
        identity: &std::path::Path,
    ) -> Self {
        let tag = expected.map(|f| nuvira_discovery::server_tag(f)).unwrap_or_default();
        // Only by ID (not an alias), for a server already known, with a password (a
        // support ticket or a hand-over token need the server).
        let password = password
            .filter(|p| {
                !p.starts_with(crate::SUPPORT_TICKET)
                    && !p.starts_with(crate::HANDOVER_TOKEN)
                    && !p.starts_with(crate::RESUME_TOKEN)
            })
            .unwrap_or_default()
            .to_string();
        let usable = !tag.is_empty() && nuvira_discovery::valid_id(device_id) && !password.is_empty();
        let search = usable.then(|| {
            tokio::spawn(async {
                nuvira_discovery::scan(Duration::from_millis(2500)).await.unwrap_or_default()
            })
        });
        LanTry { search, own_id: own_id(identity, &tag), tag, device_id: device_id.to_string(), password }
    }

    /// `None` when the computer is not announced here for a direct connection.
    async fn connect(&mut self, identity: &nuvira_transport::identity::Identity) -> Option<Result<Opened>> {
        let found = self.search.take()?.await.ok()?;
        let pc = found.into_iter().find(|f| f.id == self.device_id && f.server == self.tag && f.port != 0)?;
        let key = pc.key_bytes()?;
        let addrs: Vec<std::net::SocketAddr> =
            pc.addrs.iter().map(|a| std::net::SocketAddr::from((*a, pc.port))).collect();
        info!(?addrs, "no connection through the server: the computer is on the local network, connecting directly");
        Some(self.direct(identity, &addrs, key).await)
    }

    async fn direct(
        &self,
        identity: &nuvira_transport::identity::Identity,
        addrs: &[std::net::SocketAddr],
        key: [u8; 32],
    ) -> Result<Opened> {
        use nuvira_transport::lan;
        let conn = lan::connect(identity, addrs, key).await?;
        let (send, recv) = conn.open_bi().await?;
        let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
        let hello = nuvira_proto::v1::LanHello {
            viewer_id: self.own_id.clone(),
            viewer_name: nuvira_transport::device_name(),
            app_version: env!("CARGO_PKG_VERSION").into(),
        };
        lan::send_hello(&mut tx, hello).await?;
        if let Err(message) = lan::viewer_exchange(&conn, &mut tx, &mut rx, &self.password).await? {
            conn.close(0u32.into(), b"refused");
            // Nothing matched: a wrong password, or not the computer it claims to be.
            let message = if message.is_empty() { "@viewer.lan_refused".to_string() } else { message };
            return Err(Denied(message).into());
        }
        let remote = nuvira_transport::p2p::canonical(conn.remote_address());
        info!(%remote, "connected on the local network without the server");
        Ok((conn, true, None, PathInfo { path: "lan", session_id: None, credentials: None }))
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
    audio: bool,
) -> Result<(FramedSend, FramedRecv, Option<FramedSend>, Option<FramedRecv>, bool, bool)> {
    let (send, recv) = conn.open_bi().await?;
    let mut ctrl_tx = FramedSend::new(send);
    let mut ctrl_rx = FramedRecv::new(recv);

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
            print: !terminal_only && crate::printing::available(),
            recording: !terminal_only,
            audio: audio && !terminal_only && conn.max_datagram_size().is_some(),
            // The remote pointer drawn here: its shape as this computer's pointer.
            cursor: !terminal_only && std::env::var_os("NUVIRA_NO_CURSOR").is_none(),
            // Shapes kept by serial and taken as PNG (NUVIRA_NO_CURSOR_CACHE: as a
            // viewer of 0.26, for tests).
            cursor_cache: std::env::var_os("NUVIRA_NO_CURSOR_CACHE").is_none(),
            // Files copied there offered on this clipboard, and the other way.
            clipboard_files: !terminal_only,
            // A session handed over to this viewer is taken over (it connects again).
            handover: !terminal_only,
            // Switch sides: this program can show its own screen (the app's).
            switch_sides: !terminal_only && crate::REVERSE_HOST.get().is_some(),
            // The two-factor code is asked for (CodeRequired).
            two_factor: true,
            // The technician's microphone can be sent (SetMicrophone).
            microphone: !terminal_only && nuvira_audio::microphone::available(),
            // The end by the person at the PC comes as "@agent.ended_at_computer".
            end_reason: true,
            // It can use the system tools; with terminal_only, a session without the
            // screen with all the tools (`--terminal` alone keeps the terminal session).
            system_tools: !terminal_only || no_screen,
            // It can show the remote camera (S5) in a window of its own: not in the
            // sessions without the screen.
            camera: !terminal_only,
            // It has the saved credentials' window (S6): not without the screen.
            credentials: !terminal_only,
            // When the agent at the sign-in screen ends (someone signed in) it says
            // so, and the window connects again to the desktop's agent by itself.
            signin_reconnect: !terminal_only,
            // When the session in progress there is closing (its viewer vanished)
            // the window waits and asks again for a session of its own.
            waits_while_closing: !terminal_only,
            // After a network loss it connects again by itself with the agent's
            // token (ResumeToken), for up to 2 minutes.
            auto_reconnect: !terminal_only,
            ..Default::default()
        })))
        .await?;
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
        });
        return Ok((ctrl_tx, ctrl_rx, None, None, false, false));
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
        microphone: agent.microphone && !terminal_only && nuvira_audio::microphone::available(),
        annotations: agent.annotations && !terminal_only,
        system_tools: agent.system_tools,
        camera: agent.camera && !terminal_only,
        credentials: agent.credentials && !terminal_only,
    });

    let input_tx = FramedSend::new(conn.open_uni().await?);
    tracing::debug!("input channel open");
    // With datagrams there is no video stream.
    let video_rx = match video_datagrams {
        true => None,
        false => Some(FramedRecv::new(conn.accept_uni().await?)),
    };
    tracing::debug!("video channel accepted");
    Ok((ctrl_tx, ctrl_rx, Some(input_tx), video_rx, agent.audio, agent.clipboard_files))
}

#[cfg(test)]
mod tests {
    use super::auth_of;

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
}
