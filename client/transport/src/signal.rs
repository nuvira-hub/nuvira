//! Signalling connection with nuvira-server: device registration (proof of
//! the key), then exchange of requests and routes.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::{Challenge, ClientMessage, Proof, Register, ServerMessage, client_message, server_message};
use quinn::ClientConfig;
use quinn::crypto::rustls::QuicClientConfig;

use crate::identity::Identity;
use crate::ways::Avoid;
use crate::{
    Fingerprint, FramedRecv, FramedSend, PinnedCert, ServerTransport, provider, signal_transport_config,
};

/// Signalling ALPN (must match the server's).
const ALPN: &[u8] = b"nuvira-signal/1";
/// Signalling protocol version: 2 = the agent applies the limits of each session
/// (`Incoming.limits`); 3 = the viewer knows the message key
/// `@agent.device_no_answer` (client/i18n), which the server then sends when a
/// request expires without any answer from the agent.
pub const PROTOCOL_VERSION: u32 = 3;
/// Prefix signed together with the nonce (as in the server).
const REGISTER_CONTEXT: &[u8] = b"nuvira-register-v1";
/// The same for a proof bound to the connection ([`register_proof`]).
const REGISTER_BOUND_CONTEXT: &[u8] = b"nuvira-register-v2";
const REGISTER_EXPORTER: &[u8] = b"EXPORTER-nuvira-register";
/// Default UDP port of nuvira-server.
pub const DEFAULT_PORT: u16 = 21116;

/// NuviraHub's public server, used when no server is set.
pub const PUBLIC_SERVER: &str = "connect.nuvirahub.dev";
/// Its certificate fingerprint, built in: even the first connection is checked.
const PUBLIC_SERVER_KEY: &str = "9e6828e460bf9fa4745babf35878ae68ee728f0d8ac266e0ad097874e0e64052";

/// The server to use: `server`, or the public one when it is empty.
pub fn server_or_public(server: &str) -> &str {
    match server.trim() {
        "" => PUBLIC_SERVER,
        s => s,
    }
}

pub struct Signal {
    pub device_id: String,
    /// Rules of the server for its devices (all off from servers without them).
    pub policy: nuvira_proto::v1::Policy,
    /// Optional modules of the server (NuviraHub Pro), e.g. "pro.address_book".
    pub features: Vec<String>,
    /// The device's alias on the server, and why the one it asked for is not it.
    pub alias: String,
    pub alias_error: String,
    /// Who may connect to this device by the console's lists (NuviraHub Pro, A1),
    /// as far as the device can check it: `None` without a list.
    pub console_access: Option<nuvira_proto::v1::ConsoleAccess>,
    /// Server address: it is also the relay address.
    pub server: SocketAddr,
    /// Fingerprint of the server certificate seen in this connection.
    pub server_fingerprint: Fingerprint,
    /// Transport the server was reached with: sessions will use the same one.
    pub transport: ServerTransport,
    pub tx: SignalSender,
    pub rx: SignalReceiver,
    /// The QUIC connection: further streams carry files to the server (Upload).
    pub conn: quinn::Connection,
}

pub struct SignalSender(FramedSend);
pub struct SignalReceiver(FramedRecv);

impl SignalSender {
    pub async fn send(&mut self, msg: client_message::Msg) -> Result<()> {
        self.0.send(&ClientMessage { msg: Some(msg) }).await
    }
}

impl SignalReceiver {
    /// Next message from the server; `None` if it closed the connection.
    pub async fn recv(&mut self) -> Result<Option<server_message::Msg>> {
        Ok(self.0.recv::<ServerMessage>().await?.and_then(|m| m.msg))
    }
}

/// Which transport to use towards the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportMode {
    /// UDP; if it does not answer within a few seconds, WebSocket, on the
    /// server's port and then over TLS on port 443.
    #[default]
    Auto,
    Udp,
    WebSocket,
}

/// Time given to the QUIC handshake over UDP before trying the WebSocket (the
/// registration that follows a handshake done is waited for over UDP).
const UDP_ATTEMPT: std::time::Duration = std::time::Duration::from_secs(4);

/// Time a UDP handshake with the server gets before it is started again, once,
/// from a new socket (review NET-13): a handshake answered in time takes one
/// round trip. A socket can be the wrong one: the server's relay forwards
/// datagrams by source address before its QUIC listener sees them, so a new
/// socket that gets the port of a recent session's (a link the relay still
/// keeps, on Linux and macOS) has its Initials forwarded to the old peer. With
/// [`TransportMode::Auto`] the second try has what is left of [`UDP_ATTEMPT`].
const UDP_HANDSHAKE_RETRY: std::time::Duration = std::time::Duration::from_secs(3);

/// With [`TransportMode::Auto`], how long the registration is waited for over UDP
/// once the handshake is done, before the WebSocket is tried after all (a path
/// that lets the handshake through and then loses the rest).
const UDP_REGISTER_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// How long the WebSocket on the server's port has before the one on port 443
/// ([`ws::tls_url`](crate::ws::tls_url)) is tried next to it: a network that
/// drops the first one's packets would otherwise cost its whole timeout.
const TLS_HEAD_START: std::time::Duration = std::time::Duration::from_secs(3);

/// The server's handshake went through and nothing after it: the network lets
/// connections start and then cuts them.
#[derive(Debug)]
pub struct CutOff;

impl std::fmt::Display for CutOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server answered and then nothing arrived any more, before the registration was done")
    }
}

impl std::error::Error for CutOff {}

/// [`register`], waiting at most [`UDP_REGISTER_WAIT`]: [`CutOff`] after it, or
/// when the connection was lost meanwhile.
async fn register_in_time(
    open: Open,
    server: SocketAddr,
    transport: ServerTransport,
    identity: &Identity,
    device: &DeviceInfo<'_>,
) -> Result<Signal> {
    let registering = Box::pin(register(open, server, transport, identity, device));
    match tokio::time::timeout(UDP_REGISTER_WAIT, registering).await {
        Ok(Err(e)) if is_unreachable(&e) => Err(e.context(CutOff)),
        Ok(result) => result,
        Err(_) => Err(CutOff.into()),
    }
}

/// Whether trying another way to the server can help after `e`.
fn worth_another_way(e: &anyhow::Error) -> bool {
    // A certificate that is not the server's, or a refusal of the registration,
    // would be the same everywhere.
    !e.chain().any(|c| {
        matches!(
            c.downcast_ref::<quinn::ConnectionError>(),
            Some(quinn::ConnectionError::TransportError(_) | quinn::ConnectionError::ConnectionClosed(_))
        )
    })
}

// The futures below are boxed: one inside the other they are large, and the
// agent's main thread has 1 MB of stack on Windows.

/// Registers through the WebSocket `ws_url`, or through `tls_url` (the same one
/// over TLS on port 443) when the first does not open or is cut at once; the
/// other way round when `avoid` leaves the first out.
async fn connect_ws(
    server: SocketAddr,
    ws_url: &str,
    tls_url: Option<String>,
    avoid: Avoid,
    expected: Option<Fingerprint>,
    identity: &Identity,
    device: &DeviceInfo<'_>,
) -> Result<Signal> {
    let plain = ServerTransport::WebSocket(ws_url.to_string());
    let Some(tls_url) = tls_url else {
        let open = Box::pin(handshake(server, &plain, expected)).await?;
        return register_in_time(open, server, plain, identity, device).await;
    };
    let tls = ServerTransport::WebSocket(tls_url.clone());
    if avoid.websocket {
        match Box::pin(handshake(server, &tls, expected)).await {
            Ok(open) => return register_in_time(open, server, tls, identity, device).await,
            Err(e) if !worth_another_way(&e) => return Err(e),
            // No proxy on port 443: the server's port is all there is.
            Err(e) => {
                tracing::info!("nuvira-server not reachable through {tls_url} ({e:#}): trying {ws_url}");
                let open = Box::pin(handshake(server, &plain, expected)).await?;
                return register_in_time(open, server, plain, identity, device).await;
            }
        }
    }
    // Only the handshakes run side by side: the device registers on one way at a
    // time.
    let opened = {
        let mut first = Box::pin(handshake(server, &plain, expected));
        match tokio::time::timeout(TLS_HEAD_START, &mut first).await {
            Ok(result) => result.map(|open| (open, &plain)),
            Err(_) => {
                tracing::info!("no answer yet through {ws_url}: trying {tls_url} too");
                let mut second = Box::pin(handshake(server, &tls, expected));
                tokio::select! {
                    result = &mut first => match result {
                        Ok(open) => Ok((open, &plain)),
                        Err(e) if !worth_another_way(&e) => Err(e),
                        // Most servers have nothing on port 443: what the
                        // server's own port said.
                        Err(e) => return match second.await {
                            Ok(open) => register_in_time(open, server, tls.clone(), identity, device).await,
                            Err(_) => Err(e),
                        },
                    },
                    result = &mut second => match result {
                        Ok(open) => Ok((open, &tls)),
                        Err(e) => {
                            tracing::debug!("{tls_url}: {e:#}");
                            first.await.map(|open| (open, &plain))
                        }
                    },
                }
            }
        }
    };
    let why = match opened {
        Ok((open, way)) => match register_in_time(open, server, way.clone(), identity, device).await {
            Err(e) if e.is::<CutOff>() && *way == plain => e,
            result => return result,
        },
        Err(e) if !worth_another_way(&e) => return Err(e),
        Err(e) => e,
    };
    tracing::info!("nuvira-server not reachable through {ws_url} ({why:#}): trying {tls_url}");
    match Box::pin(handshake(server, &tls, expected)).await {
        Ok(open) => register_in_time(open, server, tls, identity, device).await,
        Err(e) => {
            tracing::debug!("{tls_url}: {e:#}");
            Err(why)
        }
    }
}

/// Like [`connect`], choosing the transport: with `Auto` it tries UDP and, if the
/// server does not answer (network blocking UDP), moves to the WebSocket `ws_url`
/// and to the one over TLS on port 443.
pub async fn connect_auto(
    server: SocketAddr,
    ws_url: &str,
    mode: TransportMode,
    expected: Option<Fingerprint>,
    identity: &Identity,
    device: &DeviceInfo<'_>,
) -> Result<Signal> {
    connect_avoiding(server, ws_url, mode, Avoid::default(), expected, identity, device).await
}

/// [`connect_auto`] leaving out the ways this network cuts ([`crate::ways`]).
pub async fn connect_avoiding(
    server: SocketAddr,
    ws_url: &str,
    mode: TransportMode,
    avoid: Avoid,
    expected: Option<Fingerprint>,
    identity: &Identity,
    device: &DeviceInfo<'_>,
) -> Result<Signal> {
    let tls_url = crate::ws::tls_url(ws_url);
    match mode {
        TransportMode::Udp => connect(server, &ServerTransport::Udp, expected, identity, device).await,
        TransportMode::WebSocket => {
            Box::pin(connect_ws(server, ws_url, tls_url, avoid, expected, identity, device)).await
        }
        TransportMode::Auto if avoid.udp => {
            tracing::info!("this network cuts UDP: trying the WebSocket {ws_url}");
            Box::pin(connect_ws(server, ws_url, tls_url, avoid, expected, identity, device)).await
        }
        TransportMode::Auto => {
            // UDP_ATTEMPT is for the QUIC handshake only: once it is done the
            // server answers over UDP, and a registration slow to come back (the
            // server's database waiting on a busy disk) would be just as slow
            // through the WebSocket, after a second registration of the device.
            let opening = Box::pin(handshake(server, &ServerTransport::Udp, expected));
            let udp = tokio::time::timeout(UDP_ATTEMPT, opening).await;
            let why = match udp {
                Ok(Ok(open)) => {
                    match register_in_time(open, server, ServerTransport::Udp, identity, device).await {
                        Err(e) if e.is::<CutOff>() => format!("{e:#}"),
                        result => return result,
                    }
                }
                // The server answered but refuses (fingerprint): the WebSocket would not change anything.
                Ok(Err(e)) if !is_unreachable(&e) => return Err(e),
                Ok(Err(e)) => format!("{e:#}"),
                Err(_) => "no answer".into(),
            };
            tracing::info!("nuvira-server not reachable over UDP ({why}): trying the WebSocket {ws_url}");
            Box::pin(connect_ws(server, ws_url, tls_url, avoid, expected, identity, device)).await
        }
    }
}

/// Whether a QUIC server answers over UDP at `server`, without connecting to it:
/// a packet with an unknown QUIC version gets a Version Negotiation back (RFC 9000,
/// 6.1). Used while signalling goes through the WebSocket to notice that UDP gets
/// through again; nothing is registered and no session is touched.
pub async fn udp_answers(server: SocketAddr) -> bool {
    let bind: SocketAddr = if server.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { ([0u16; 8], 0).into() };
    let Ok(socket) = tokio::net::UdpSocket::bind(bind).await else { return false };
    let mut ids = [0u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut ids);
    let probe = version_probe(ids[..8].try_into().expect("8"), ids[8..].try_into().expect("8"));
    for _ in 0..3 {
        if socket.send_to(&probe, server).await.is_err() {
            return false;
        }
        let mut buf = [0u8; 1500];
        let answer =
            tokio::time::timeout(std::time::Duration::from_secs(1), socket.recv_from(&mut buf)).await;
        if let Ok(Ok((n, from))) = answer
            && from == server
            && is_version_negotiation(&buf[..n])
        {
            return true;
        }
    }
    false
}

/// A client Initial-sized long-header packet with a reserved version (0x1a2a3a4a).
fn version_probe(dcid: &[u8; 8], scid: &[u8; 8]) -> Vec<u8> {
    let mut p = vec![0xC0, 0x1a, 0x2a, 0x3a, 0x4a, 8];
    p.extend_from_slice(dcid);
    p.push(8);
    p.extend_from_slice(scid);
    p.resize(1200, 0);
    p
}

/// A long-header packet with version 0: Version Negotiation.
fn is_version_negotiation(packet: &[u8]) -> bool {
    packet.len() >= 7 && packet[0] & 0x80 != 0 && packet[1..5] == [0, 0, 0, 0]
}

/// Does the error mean the server was not reached (rather than a refusal)?
pub fn is_unreachable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<quinn::ConnectionError>(),
            Some(quinn::ConnectionError::TimedOut | quinn::ConnectionError::Reset)
        ) || c.downcast_ref::<std::io::Error>().is_some()
    })
}

/// What to ask the server to connect to: the ID's digits (spaces and dashes
/// typed with it ignored), or an alias as typed, trimmed and in lower case.
pub fn target(typed: &str) -> String {
    let typed = typed.trim();
    if typed.chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.')) {
        typed.chars().filter(char::is_ascii_digit).collect()
    } else {
        typed.to_lowercase()
    }
}

/// A `target` the server can resolve: 9 digits, or an alias (3 to 32 of a-z,
/// 0-9 and "-", at least one letter, no "-" at the ends; docs/46-aliases.md).
pub fn valid_target(target: &str) -> bool {
    let b = target.as_bytes();
    if b.iter().all(u8::is_ascii_digit) {
        return b.len() == 9;
    }
    (3..=32).contains(&b.len())
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b.iter().any(u8::is_ascii_lowercase)
}

/// How the device introduces itself to the server.
pub struct DeviceInfo<'a> {
    pub name: &'a str,
    /// Not reachable: it receives no connection requests (viewer, app using the address book).
    pub reachable: bool,
    /// The alias it keeps (agents; `None`: the server's stays).
    pub alias: Option<String>,
}

/// Random bytes of this process, sent in every registration (`Register.instance`):
/// the server tells a reconnection of the same process from a new one.
pub fn instance() -> &'static [u8; 16] {
    static INSTANCE: std::sync::OnceLock<[u8; 16]> = std::sync::OnceLock::new();
    INSTANCE.get_or_init(|| {
        let mut bytes = [0u8; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("random generator");
        bytes
    })
}

/// Connects to nuvira-server and registers the device. With `expected` the server
/// certificate must have that fingerprint; without it, any fingerprint is accepted
/// and returned in `server_fingerprint` (to be remembered: see [`known_server`]).
pub async fn connect(
    server: SocketAddr,
    transport: &ServerTransport,
    expected: Option<Fingerprint>,
    identity: &Identity,
    device: &DeviceInfo<'_>,
) -> Result<Signal> {
    let open = handshake(server, transport, expected).await?;
    register(open, server, transport.clone(), identity, device).await
}

/// A QUIC connection to the server whose handshake is done, with the
/// fingerprint of the certificate it showed.
struct Open {
    conn: quinn::Connection,
    server_fingerprint: Fingerprint,
}

/// The QUIC handshake with the server (over UDP tried again once from a new
/// socket, see [`UDP_HANDSHAKE_RETRY`]).
async fn handshake(
    server: SocketAddr,
    transport: &ServerTransport,
    expected: Option<Fingerprint>,
) -> Result<Open> {
    let seen = Arc::new(Mutex::new(None));
    let verifier = PinnedCert { expected, provider: provider(), seen: Some(seen.clone()) };
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(signal_transport_config());

    let attempt = async || -> Result<quinn::Connection> {
        let mut endpoint = crate::endpoint_for(transport, server, None, None).await?;
        endpoint.set_default_client_config(config.clone());
        endpoint
            .connect(server, "nuvira-server")?
            .await
            .with_context(|| format!("connecting to nuvira-server {server}"))
    };
    let conn = match transport {
        ServerTransport::Udp => match tokio::time::timeout(UDP_HANDSHAKE_RETRY, attempt()).await {
            Ok(conn) => conn?,
            Err(_) => {
                tracing::info!(
                    "no answer from nuvira-server {server} over UDP in {} s: trying again from a new socket",
                    UDP_HANDSHAKE_RETRY.as_secs()
                );
                attempt().await?
            }
        },
        ServerTransport::WebSocket(_) => attempt().await?,
    };
    let server_fingerprint =
        seen.lock().expect("fingerprint").expect("fingerprint stored during the handshake");
    Ok(Open { conn, server_fingerprint })
}

/// The answer to the server's challenge: a signature that holds on this
/// connection only, so that the server cannot use it to register as this device
/// with another one. An older server (`bound` not set) gets the signature of the
/// nonce alone; a server that knows bound ones takes that only from devices that
/// have not given a bound one yet.
fn register_proof(conn: &quinn::Connection, identity: &Identity, challenge: &Challenge) -> Result<Proof> {
    if !challenge.bound {
        let signature = identity.sign(&[REGISTER_CONTEXT, &challenge.nonce].concat())?;
        return Ok(Proof { signature, ..Default::default() });
    }
    let mut binding = [0u8; 32];
    conn.export_keying_material(&mut binding, REGISTER_EXPORTER, b"")
        .map_err(|_| anyhow::anyhow!("keying material of the server's connection not available"))?;
    let bound_signature = identity.sign(&[REGISTER_BOUND_CONTEXT, &binding, &challenge.nonce].concat())?;
    Ok(Proof { bound_signature, ..Default::default() })
}

/// Registers the device on a connection whose handshake is done.
async fn register(
    open: Open,
    server: SocketAddr,
    transport: ServerTransport,
    identity: &Identity,
    device: &DeviceInfo<'_>,
) -> Result<Signal> {
    let Open { conn, server_fingerprint } = open;
    let (send, recv) = conn.open_bi().await?;
    let (mut tx, mut rx) = (SignalSender(FramedSend::new(send)), SignalReceiver(FramedRecv::new(recv)));
    tx.send(client_message::Msg::Register(Register {
        public_key: identity.public_key().to_vec(),
        device_name: device.name.to_string(),
        os: std::env::consts::OS.into(),
        app_version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: PROTOCOL_VERSION,
        api_only: !device.reachable,
        alias: device.alias.clone(),
        instance: instance().to_vec(),
    }))
    .await?;

    let challenge = match rx.recv().await? {
        Some(server_message::Msg::Challenge(c)) => c,
        Some(server_message::Msg::Error(e)) => bail!("the server refuses the registration: {}", e.message),
        other => bail!("unexpected answer to the registration: {other:?}"),
    };
    tx.send(client_message::Msg::Proof(register_proof(&conn, identity, &challenge)?)).await?;
    let (device_id, policy, features, alias, alias_error, console_access) = match rx.recv().await? {
        Some(server_message::Msg::Registered(r)) => {
            (r.device_id, r.policy.unwrap_or_default(), r.features, r.alias, r.alias_error, r.console_access)
        }
        Some(server_message::Msg::Error(e)) => bail!("the server refuses the registration: {}", e.message),
        other => bail!("unexpected answer to the registration: {other:?}"),
    };
    Ok(Signal {
        device_id,
        policy,
        features,
        alias,
        alias_error,
        console_access,
        server,
        server_fingerprint,
        transport,
        tx,
        rx,
        conn,
    })
}

/// Fingerprints of the servers already seen (`servers.txt` in the data folder): at
/// the first connection the fingerprint is remembered, afterwards it must not change.
///
/// One line per server, `server fingerprint`, with the server as it was given.
/// Lookups compare servers by [`key`](known_server::key) (review NET-7): "NAS",
/// "nas" and "nas:21116" are one server, also in lines written by older versions.
pub mod known_server {
    use std::path::{Path, PathBuf};

    use super::*;

    fn path() -> PathBuf {
        crate::identity::data_dir().join("servers.txt")
    }

    /// The server compared by lookups: lower case, the default port added, an IP
    /// address in its canonical form (`[::1]:21116`).
    pub fn key(server: &str) -> String {
        let server = server.trim().to_ascii_lowercase();
        if let Ok(addr) = server.parse::<SocketAddr>() {
            return addr.to_string();
        }
        if let Ok(ip) = server.parse::<std::net::IpAddr>() {
            return SocketAddr::new(ip, DEFAULT_PORT).to_string();
        }
        match server.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') && port.parse::<u16>().is_ok() => server,
            _ => format!("{server}:{DEFAULT_PORT}"),
        }
    }

    pub fn get(server: &str) -> Option<Fingerprint> {
        // An empty setting is the public server (as for the connection itself).
        let server = super::server_or_public(server);
        if key(server) == key(PUBLIC_SERVER) {
            return crate::parse_fingerprint(PUBLIC_SERVER_KEY).ok();
        }
        get_in(&path(), server)
    }

    fn get_in(path: &Path, server: &str) -> Option<Fingerprint> {
        let text = std::fs::read_to_string(path).ok()?;
        find(&text, &key(server))
    }

    /// The fingerprint of the first line for `key` (as before: a later line for the
    /// same server never replaces it).
    fn find(text: &str, key: &str) -> Option<Fingerprint> {
        text.lines()
            .filter_map(|l| l.split_once(' '))
            .find(|(s, _)| self::key(s) == key)
            .and_then(|(_, fp)| crate::parse_fingerprint(fp).ok())
    }

    pub fn remember(server: &str, fp: &Fingerprint) -> Result<()> {
        remember_in(&path(), server, fp)
    }

    /// Adds `server` unless a line for it exists (another program may have
    /// remembered it since this one looked), through a new file renamed over the
    /// old one: a reader never sees the file empty or half written (review NET-7;
    /// it used to be truncated and rewritten in place). Two programs remembering
    /// at the same moment can still lose one line: that server is then simply
    /// remembered again at its next connection.
    fn remember_in(path: &Path, server: &str, fp: &Fingerprint) -> Result<()> {
        static WRITING: Mutex<()> = Mutex::new(());
        let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if find(&text, &key(server)).is_some() {
            return Ok(());
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("{} {}\n", server.trim(), crate::fingerprint_hex(fp)));
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let partial = path.with_extension(format!("txt-new-{}", std::process::id()));
        let written = std::fs::write(&partial, &text).and_then(|()| std::fs::rename(&partial, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        written.with_context(|| format!("writing {}", path.display()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn temp_dir(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("nuvira-known-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        #[test]
        fn keys() {
            assert_eq!(key("NAS"), "nas:21116");
            assert_eq!(key(" nas:21116 "), "nas:21116");
            assert_eq!(key("Nas.Example:21117"), "nas.example:21117");
            assert_eq!(key("192.168.1.5"), "192.168.1.5:21116");
            assert_eq!(key("192.168.1.5:21116"), "192.168.1.5:21116");
            assert_eq!(key("::1"), "[::1]:21116");
            assert_eq!(key("[0:0::1]:21116"), "[::1]:21116");
            assert_eq!(key("FE80::1"), "[fe80::1]:21116");
            assert_ne!(key("nas:21117"), key("nas"));
        }

        #[test]
        fn one_line_per_server_and_any_spelling_finds_it() {
            let dir = temp_dir("spelling");
            let path = dir.join("servers.txt");
            let (a, b) = ([1u8; 32], [2u8; 32]);
            remember_in(&path, "NAS", &a).unwrap();
            remember_in(&path, "nas:21116", &b).unwrap();
            remember_in(&path, "nas", &b).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(text, format!("NAS {}\n", crate::fingerprint_hex(&a)));
            for spelling in ["nas", "NAS", "nas:21116", " Nas:21116"] {
                assert_eq!(get_in(&path, spelling), Some(a), "{spelling}");
            }
            assert_eq!(get_in(&path, "nas:21117"), None);
            // Another port is another server.
            remember_in(&path, "nas:21117", &b).unwrap();
            assert_eq!(get_in(&path, "NAS:21117"), Some(b));
            assert_eq!(get_in(&path, "nas"), Some(a));
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn lines_of_older_versions_stay_readable() {
            let dir = temp_dir("old");
            let path = dir.join("servers.txt");
            let (a, b) = ([3u8; 32], [4u8; 32]);
            // Older versions appended one line per spelling, and the last line may
            // lack its newline.
            let old = format!("Nas {}\nnas:21116 {}", crate::fingerprint_hex(&a), crate::fingerprint_hex(&b));
            std::fs::write(&path, &old).unwrap();
            assert_eq!(get_in(&path, "nas:21116"), Some(a));
            remember_in(&path, "other", &b).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(text, format!("{old}\nother {}\n", crate::fingerprint_hex(&b)));
            assert_eq!(get_in(&path, "OTHER:21116"), Some(b));
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn readers_never_see_the_file_empty_while_it_is_rewritten() {
            use std::sync::atomic::{AtomicBool, Ordering};
            let dir = temp_dir("race");
            let path = dir.join("servers.txt");
            let first = [9u8; 32];
            remember_in(&path, "first", &first).unwrap();
            let done = Arc::new(AtomicBool::new(false));
            let writers: Vec<_> = (0..2u8)
                .map(|w| {
                    let path = path.clone();
                    std::thread::spawn(move || {
                        for i in 0..200u32 {
                            remember_in(&path, &format!("s{w}-{i}"), &[w; 32]).unwrap();
                        }
                    })
                })
                .collect();
            let reader = {
                let (path, done) = (path.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut reads = 0u32;
                    while !done.load(Ordering::Relaxed) || reads < 100 {
                        assert_eq!(get_in(&path, "first"), Some(first), "read {reads}");
                        reads += 1;
                    }
                    reads
                })
            };
            for w in writers {
                w.join().unwrap();
            }
            done.store(true, Ordering::Relaxed);
            assert!(reader.join().unwrap() >= 100);
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(text.lines().count(), 401);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file left");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe is a client long-header packet of Initial size with the reserved
    /// version; only a long header with version 0 counts as the answer.
    #[test]
    fn version_probe_shape() {
        let p = version_probe(&[1; 8], &[2; 8]);
        assert_eq!(p.len(), 1200);
        assert_eq!(&p[..6], &[0xC0, 0x1a, 0x2a, 0x3a, 0x4a, 8]);
        assert!(is_version_negotiation(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]));
        assert!(!is_version_negotiation(&[0x40, 0, 0, 0, 0, 0, 0]));
        assert!(!is_version_negotiation(&[0x80, 0, 0, 0, 1, 0, 0]));
        assert!(!is_version_negotiation(&[0x80, 0, 0]));
    }

    /// A real QUIC endpoint (quinn, as nuvira-server's) answers the probe; a port
    /// with nobody behind does not.
    #[tokio::test]
    async fn udp_answers_a_quic_server_only() {
        let (config, _) = crate::server_config().unwrap();
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        assert!(udp_answers(server.local_addr().unwrap()).await);
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(!udp_answers(silent.local_addr().unwrap()).await);
    }

    /// A signalling server that completes the QUIC handshake and refuses every
    /// registration, `delay` after the Register.
    fn refusing_server(delay: std::time::Duration) -> SocketAddr {
        let cert = rcgen::generate_simple_self_signed(vec!["nuvira-server".to_string()]).unwrap();
        let cert_der = rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
            cert.signing_key.serialize_der(),
        ));
        let mut tls = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key)
            .unwrap();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let config = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap(),
        ));
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                tokio::spawn(async move {
                    let conn = incoming.await?;
                    let (send, recv) = conn.accept_bi().await?;
                    let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
                    rx.recv::<ClientMessage>().await?;
                    tokio::time::sleep(delay).await;
                    let error =
                        nuvira_proto::v1::Error { message: "test refusal".into(), ..Default::default() };
                    tx.send(&ServerMessage { msg: Some(server_message::Msg::Error(error)) }).await?;
                    conn.closed().await;
                    anyhow::Ok(())
                });
            }
        });
        server_addr
    }

    /// Review NET-13 (b): the first socket's packets go nowhere (as when the relay
    /// forwards them to a stale link); the handshake is started again from a new
    /// socket after 3 s and reaches the server, which here answers the
    /// registration with an error.
    #[tokio::test]
    async fn handshake_tried_again_from_a_new_socket() {
        use std::net::UdpSocket;
        use std::time::{Duration, Instant};

        let server_addr = refusing_server(Duration::ZERO);

        // In front of it: drops everything from the first client address.
        let front = UdpSocket::bind("127.0.0.1:0").unwrap();
        let front_addr = front.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut first = None;
            let mut backs: Vec<(SocketAddr, Arc<UdpSocket>)> = Vec::new();
            let mut buf = [0u8; 2048];
            while let Ok((n, from)) = front.recv_from(&mut buf) {
                if *first.get_or_insert(from) == from {
                    continue;
                }
                let back = match backs.iter().find(|(c, _)| *c == from) {
                    Some((_, b)) => b.clone(),
                    None => {
                        let b = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
                        b.connect(server_addr).unwrap();
                        let (b2, front2) = (b.clone(), front.try_clone().unwrap());
                        std::thread::spawn(move || {
                            let mut buf = [0u8; 2048];
                            while let Ok(n) = b2.recv(&mut buf) {
                                let _ = front2.send_to(&buf[..n], from);
                            }
                        });
                        backs.push((from, b.clone()));
                        b
                    }
                };
                let _ = back.send(&buf[..n]);
            }
        });

        let dir = std::env::temp_dir().join(format!("nuvira-signal-retry-{}", std::process::id()));
        let identity = Identity::load_or_create(&dir.join("device.key")).unwrap();
        let device = DeviceInfo { name: "test", reachable: false, alias: None };
        let start = Instant::now();
        let err = connect(front_addr, &ServerTransport::Udp, None, &identity, &device)
            .await
            .err()
            .expect("refused")
            .to_string();
        let took = start.elapsed();
        // The refusal proves the retry: without it the first handshake would end in
        // a timeout error, never reaching the server.
        assert_eq!(err, "the server refuses the registration: test refusal");
        // The retry waited its 3 s first. The second handshake takes one round trip
        // on 127.0.0.1, but a heavily loaded machine has taken 5 s for it (8 s in
        // all, lot 19 on the NUC): generous upper bound, only against a hang.
        assert!(
            took >= UDP_HANDSHAKE_RETRY && took < UDP_HANDSHAKE_RETRY + Duration::from_secs(15),
            "{took:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A WebSocket tunnel to the UDP server `to`, over TLS or not.
    async fn tunnel(to: SocketAddr, tls: bool) -> String {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tls.then(crate::ws::test_tls);
        async fn serve(
            io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
            to: SocketAddr,
        ) -> Result<()> {
            let (mut sink, mut stream) = tokio_tungstenite::accept_async(io).await?.split();
            let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
            udp.connect(to).await?;
            let mut buf = [0u8; 2048];
            loop {
                tokio::select! {
                    n = udp.recv(&mut buf) => sink.send(Message::Binary(buf[..n?].to_vec().into())).await?,
                    msg = stream.next() => match msg {
                        Some(Ok(Message::Binary(data))) => { udp.send(&data).await?; }
                        Some(Ok(_)) => {}
                        _ => return Ok(()),
                    },
                }
            }
        }
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(acceptor) => serve(acceptor.accept(tcp).await?, to).await,
                        None => serve(tcp, to).await,
                    }
                });
            }
        });
        format!("{}://localhost:{port}/nuvira", if tls { "wss" } else { "ws" })
    }

    /// A TCP port nobody listens on.
    fn closed_url() -> String {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("ws://{}/nuvira", closed.local_addr().unwrap())
    }

    /// [`connect_ws`] with a device of its own: how it ended, and after how long.
    async fn through_ws(ws_url: &str, tls_url: Option<String>, avoid: Avoid) -> (anyhow::Error, u64) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nuvira-signal-ws-{}-{n}", std::process::id()));
        let identity = Identity::load_or_create(&dir.join("device.key")).unwrap();
        let device = DeviceInfo { name: "test", reachable: false, alias: None };
        let start = std::time::Instant::now();
        let server = "127.0.0.1:21116".parse().unwrap();
        let e = connect_ws(server, ws_url, tls_url, avoid, None, &identity, &device).await.err();
        let _ = std::fs::remove_dir_all(dir);
        (e.expect("no server here registers anybody"), start.elapsed().as_secs())
    }

    /// Reaching the server through either tunnel gives its refusal.
    const REACHED: &str = "the server refuses the registration: test refusal";

    #[tokio::test]
    async fn port_443_when_the_servers_port_is_closed() {
        let server = refusing_server(std::time::Duration::ZERO);
        let tls = tunnel(server, true).await;
        let (e, _) = through_ws(&closed_url(), Some(tls), Avoid::default()).await;
        assert_eq!(e.to_string(), REACHED);
    }

    /// The server's port swallows everything (a firewall that drops): port 443 is
    /// tried after its head start, not after the first one's whole timeout.
    #[tokio::test]
    async fn port_443_next_to_a_port_that_never_answers() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = format!("ws://{}/nuvira", silent.local_addr().unwrap());
        let tls = tunnel(refusing_server(std::time::Duration::ZERO), true).await;
        let (e, took) = through_ws(&ws, Some(tls), Avoid::default()).await;
        assert_eq!(e.to_string(), REACHED);
        assert!((3..9).contains(&took), "{took} s");
    }

    /// The handshake goes through on the server's port and then nothing.
    #[tokio::test]
    async fn port_443_when_the_servers_port_is_cut_after_the_handshake() {
        let ws = tunnel(refusing_server(std::time::Duration::from_secs(3600)), false).await;
        let tls = tunnel(refusing_server(std::time::Duration::ZERO), true).await;
        let (e, took) = through_ws(&ws, Some(tls), Avoid::default()).await;
        assert_eq!(e.to_string(), REACHED);
        assert!(took >= UDP_REGISTER_WAIT.as_secs(), "{took} s");
        // Without another way it is said to be a cut.
        let (e, _) = through_ws(&ws, None, Avoid::default()).await;
        assert!(e.is::<CutOff>(), "{e:#}");
    }

    /// Nothing on port 443 (most servers): what the server's own port said, and
    /// the server's port still used when it was to be avoided.
    #[tokio::test]
    async fn no_port_443() {
        let nothing = closed_url();
        let (e, _) = through_ws(&closed_url(), Some(nothing.clone()), Avoid::default()).await;
        assert!(is_unreachable(&e), "{e:#}");
        let ws = tunnel(refusing_server(std::time::Duration::ZERO), false).await;
        let avoid = Avoid { udp: true, websocket: true };
        let (e, _) = through_ws(&ws, Some(nothing), avoid).await;
        assert_eq!(e.to_string(), REACHED);
    }

    #[tokio::test]
    async fn an_avoided_port_is_left_out() {
        // Would hold the registration for an hour.
        let ws = tunnel(refusing_server(std::time::Duration::from_secs(3600)), false).await;
        let tls = tunnel(refusing_server(std::time::Duration::ZERO), true).await;
        let (e, took) = through_ws(&ws, Some(tls), Avoid { udp: true, websocket: true }).await;
        assert_eq!(e.to_string(), REACHED);
        assert!(took < 10, "{took} s");
    }

    /// A server that answers the handshake over UDP but takes longer than
    /// UDP_ATTEMPT to answer the registration (its database waiting on a busy
    /// disk) is waited for over UDP: the WebSocket would bring a second
    /// registration of the same device, no faster. Here the WebSocket goes
    /// nowhere, so only the answer over UDP gives the refusal.
    #[tokio::test]
    async fn slow_registration_waited_over_udp() {
        use std::time::{Duration, Instant};

        let delay = UDP_ATTEMPT + Duration::from_secs(1);
        let server = refusing_server(delay);
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ws_url = format!("ws://{}/nuvira", closed.local_addr().unwrap());
        drop(closed);
        let dir = std::env::temp_dir().join(format!("nuvira-signal-slow-{}", std::process::id()));
        let identity = Identity::load_or_create(&dir.join("device.key")).unwrap();
        let device = DeviceInfo { name: "test", reachable: false, alias: None };
        let start = Instant::now();
        let err = connect_auto(server, &ws_url, TransportMode::Auto, None, &identity, &device)
            .await
            .err()
            .expect("refused")
            .to_string();
        assert_eq!(err, "the server refuses the registration: test refusal");
        assert!(start.elapsed() >= delay, "{:?}", start.elapsed());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn targets() {
        assert_eq!(target(" 123 456 789 "), "123456789");
        assert_eq!(target("123-456-789"), "123456789");
        assert_eq!(target(" Ufficio-Mario "), "ufficio-mario");
        assert_eq!(target("pc1"), "pc1");
        assert!(valid_target("123456789"));
        assert!(valid_target("ufficio-mario"));
        assert!(!valid_target("12345678"));
        assert!(!valid_target("-abc"));
        assert!(!valid_target("ab"));
        assert!(!valid_target("123-456"));
        assert!(!valid_target("caffè"));
    }

    #[test]
    fn public_server() {
        assert_eq!(server_or_public(""), PUBLIC_SERVER);
        assert_eq!(server_or_public("  "), PUBLIC_SERVER);
        assert_eq!(server_or_public("nas.example:21117"), "nas.example:21117");
        let key = known_server::get(PUBLIC_SERVER).expect("built-in fingerprint");
        assert_eq!(known_server::get("CONNECT.nuvirahub.dev:21116"), Some(key));
        // no server set: the public one, so its tag filters "On this network"
        assert_eq!(known_server::get(""), Some(key));
        assert_eq!(known_server::get("  "), Some(key));
        assert_eq!(crate::fingerprint_hex(&key), PUBLIC_SERVER_KEY);
    }

    /// Two connections to one server: a bound proof holds on the connection it was
    /// made on, not on another; a server that does not ask for one gets the older
    /// proof.
    #[tokio::test]
    async fn proof_holds_on_its_connection_only() {
        let (mut config, _) = crate::server_config().unwrap();
        config.transport_config(signal_transport_config());
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let verifier = PinnedCert { expected: None, provider: provider(), seen: None };
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        tls.alpn_protocols = vec![crate::ALPN.to_vec()];
        let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client.set_default_client_config(ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(tls).unwrap(),
        )));
        let pair = async || {
            let (c, s) = tokio::join!(client.connect(addr, "nuvira-server").unwrap(), async {
                server.accept().await.unwrap().await
            });
            (c.unwrap(), s.unwrap())
        };
        let ((device, here), (_other, elsewhere)) = (pair().await, pair().await);

        let dir = std::env::temp_dir().join(format!("nuvira-signal-proof-{}", std::process::id()));
        let identity = Identity::load_or_create(&dir.join("device.key")).unwrap();
        let key =
            ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, identity.public_key());
        let nonce = vec![7u8; 32];
        let signed = |conn: &quinn::Connection| {
            let mut binding = [0u8; 32];
            conn.export_keying_material(&mut binding, REGISTER_EXPORTER, b"").unwrap();
            [REGISTER_BOUND_CONTEXT, &binding, &nonce].concat()
        };

        let ask = |bound| Challenge { nonce: nonce.clone(), bound };
        let proof = register_proof(&device, &identity, &ask(true)).unwrap();
        assert!(proof.signature.is_empty());
        key.verify(&signed(&here), &proof.bound_signature).unwrap();
        assert!(key.verify(&signed(&elsewhere), &proof.bound_signature).is_err());

        let old = register_proof(&device, &identity, &ask(false)).unwrap();
        assert!(old.bound_signature.is_empty());
        key.verify(&[REGISTER_CONTEXT, &nonce].concat(), &old.signature).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
