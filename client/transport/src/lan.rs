//! Direct connection on the local network without the server
//! (docs/49-lan-discovery.md), when the viewer cannot reach its server.
//!
//! The agent listens on a UDP port of its own and announces it with its public key
//! ("On this network", `nuvira_discovery`). Without a server nobody vouches for
//! that key, so before anything else the two sides prove to each other that they
//! know the same password, with SPAKE2 (RustCrypto `spake2`, Ed25519 group): one
//! exchange for each password the computer accepts (the temporary one; the
//! permanent ones through their PBKDF2 key, which is all the computer keeps). The
//! key confirmations are bound to this connection's TLS exporter, so an impostor
//! that relays the messages between two TLS sessions of its own gets nowhere, and
//! one that pretends to be the computer learns nothing it can test offline. Only
//! then the viewer sends its password as usual (`Auth`, to a computer now proven),
//! and the agent's checks run as for any other session.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::{
    LanConfirm, LanFinish, LanHello, LanMessage, LanOffer, LanProof, LanResult, LanSecret, lan_message::Msg,
};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, Endpoint, EndpointConfig, ServerConfig, TokioRuntime};
use ring::hmac;
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use tracing::debug;

use crate::identity::{Identity, PublicKey};
use crate::p2p::PeerKey;
use crate::{ALPN, FramedRecv, FramedSend, provider, session_transport_config};

/// Most passwords a computer offers (temporary, permanent, access profiles).
pub const MAX_SECRETS: usize = 8;
/// How long each step of the exchange may take.
const STEP: Duration = Duration::from_secs(15);
/// Label of the TLS exporter the confirmations are bound to.
const EXPORTER_LABEL: &[u8] = b"nuvira lan pake";
const VIEWER_SIDE: &[u8] = b"nuvira-viewer";
const AGENT_SIDE: &[u8] = b"nuvira-agent";
/// What the secret of a reconnection token is derived with ([`resume_secret_of_token`]).
const RESUME_LABEL: &[u8] = b"nuvira lan resume v2";

/// What the viewer's side of the exchange answers, without proving anything, when
/// it has no password and the computer does not offer the secret of its token
/// (an agent of 0.99.17 or before, one that does not keep its lost session, an
/// impostor): the exchange is left before the proof, so no agent counts it as a
/// wrong password. Not a refusal for good: an agent that takes over may offer
/// the secret a moment later. A key of its own, not the agent's
/// "@agent.reconnect_expired" (an agent that keeps no session for the token
/// says so before any offer): the viewer ends its reconnection on that one,
/// never on this (an agent of 0.99.17 takes the token through the server).
pub const NOTHING_TO_PROVE: &str = "@viewer.lan_no_token_here";

/// The secret proven with SPAKE2 for a reconnection token: HMAC-SHA256 keyed
/// with the token itself, of [`RESUME_LABEL`]. The agent computes it when it
/// issues the token and keeps it next to the token's SHA-256 (which checks the
/// token, `Auth.resume`): neither gives the other, so the hash alone (in the
/// Windows handover file) proves nothing on the local network, and this secret
/// alone does not open a session. The token is 256 random bits, so the secret
/// cannot be guessed.
pub fn resume_secret_of_token(token: &str) -> Vec<u8> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    hmac::sign(&key, RESUME_LABEL).as_ref().to_vec()
}

/// The agent's listener: QUIC on a port of its own (dual stack where the system
/// allows it), with the device certificate; any viewer with a device key may
/// connect, and must then prove it knows a password ([`agent_exchange`]).
pub fn listener(identity: &Identity) -> Result<Endpoint> {
    listener_on(identity, 0)
}

/// [`listener`] on UDP `port` (0: one chosen by the system). A port in use
/// fails with [`std::io::ErrorKind::AddrInUse`] (never taken over from the
/// program that holds it): the agent that comes next after a sign-in or a
/// sign-out listens where the one before it did, once that one let it go.
pub fn listener_on(identity: &Identity, port: u16) -> Result<Endpoint> {
    let (certs, key) = identity.tls_cert();
    let verifier = PeerKey { expected: None, provider: provider() };
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(certs, key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(session_transport_config());
    let socket = match port {
        0 => crate::p2p::session_udp("0.0.0.0:0".parse().expect("address"))?,
        port => crate::p2p::listening_udp(port)?,
    };
    Ok(Endpoint::new(EndpointConfig::default(), Some(config), socket, Arc::new(TokioRuntime))?)
}

/// The viewer's connection to an agent announced on the network: only to the key
/// it announced, at the first of its addresses that answers.
pub async fn connect(identity: &Identity, addrs: &[SocketAddr], agent_key: PublicKey) -> Result<Connection> {
    Dialer::new(identity, agent_key)?.connect(addrs, None).await
}

/// Called by [`Dialer::connect`] when the agent answers.
pub type Heard = Arc<dyn Fn() + Send + Sync>;

/// [`Dialer::connect`] failed because the agent refused the connection before
/// its handshake (QUIC's CONNECTION_REFUSED): an agent that is leaving does that
/// (`incoming.refuse()`), and the agent that comes next listens at the same
/// place a moment later. The text is that of any other failure.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the computer did not answer on the local network ({})", self.0)
    }
}

impl std::error::Error for Refused {}

/// The other side refused the connection before its handshake ([`Refused`]).
fn refused(e: &quinn::ConnectionError) -> bool {
    matches!(e, quinn::ConnectionError::ConnectionClosed(c) if c.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED)
}

/// The viewer's endpoint towards one agent key ([`connect`]), kept for several
/// attempts at the same place: they go out from the same UDP socket (a new
/// socket is a new flow for a firewall or an antivirus that looks at each one).
pub struct Dialer {
    endpoint: Endpoint,
}

impl Dialer {
    pub fn new(identity: &Identity, agent_key: PublicKey) -> Result<Self> {
        let (certs, key) = identity.tls_cert();
        let verifier = PeerKey { expected: Some(agent_key), provider: provider() };
        let mut tls = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(certs, key)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        config.transport_config(session_transport_config());
        let socket = crate::p2p::session_udp("0.0.0.0:0".parse().expect("address"))?;
        let mut endpoint = Endpoint::new(EndpointConfig::default(), None, socket, Arc::new(TokioRuntime))?;
        endpoint.set_default_client_config(config);
        Ok(Self { endpoint })
    }

    /// A connection at the first of `addrs` that answers, within 5 s. `heard` is
    /// called as soon as the agent answers at one of them (its first handshake
    /// packets arrived), before the handshake ends: such an attempt is worth
    /// waiting for rather than adding another one.
    pub async fn connect(&self, addrs: &[SocketAddr], heard: Option<Heard>) -> Result<Connection> {
        let mut attempts = tokio::task::JoinSet::new();
        for &addr in addrs {
            match self.endpoint.connect(addr, "nuvira-device") {
                Ok(mut connecting) => {
                    let heard = heard.clone();
                    attempts.spawn(async move {
                        if let Some(heard) = heard
                            && connecting.handshake_data().await.is_ok()
                        {
                            heard();
                        }
                        connecting.await.map_err(|e| (addr, e))
                    });
                }
                Err(e) => debug!(%addr, "direct attempt skipped: {e}"),
            }
        }
        let deadline = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(deadline);
        let mut last = None;
        let mut was_refused = false;
        loop {
            tokio::select! {
                r = attempts.join_next() => match r {
                    Some(Ok(Ok(conn))) => return Ok(conn),
                    Some(Ok(Err((addr, e)))) => {
                        debug!(%addr, "no direct connection: {e}");
                        was_refused |= refused(&e);
                        last = Some(format!("{addr}: {e}"));
                    }
                    Some(Err(e)) => debug!("attempt interrupted: {e}"),
                    None if was_refused => return Err(Refused(last.unwrap_or_default()).into()),
                    None => bail!("the computer did not answer on the local network ({})", last.unwrap_or_default()),
                },
                () = &mut deadline => bail!("the computer did not answer on the local network within 5 s"),
            }
        }
    }
}

/// The other side's device key, from its certificate.
pub fn peer_key(conn: &Connection) -> Option<PublicKey> {
    let certs = conn.peer_identity()?.downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>().ok()?;
    crate::p2p::cert_key(certs.first()?)
}

/// A password the agent accepts, as it keeps it.
pub enum AgentSecret {
    /// The password itself (the temporary one).
    Plain(String),
    /// A permanent password's PBKDF2 key, with its salt and iterations.
    Derived { salt: Vec<u8>, iterations: u32, key: Vec<u8> },
    /// The secret of the reconnection token of the session this viewer lost
    /// ([`resume_secret_of_token`]), offered only to its device key (`LanHello.resume`).
    Resume(Vec<u8>),
}

fn message(msg: Msg) -> LanMessage {
    LanMessage { msg: Some(msg) }
}

async fn receive(rx: &mut FramedRecv) -> Result<Msg> {
    match tokio::time::timeout(STEP, rx.recv::<LanMessage>()).await {
        Ok(Ok(Some(LanMessage { msg: Some(msg) }))) => Ok(msg),
        Ok(Ok(_)) => bail!("the other side closed the exchange"),
        Ok(Err(e)) => Err(e),
        Err(_) => bail!("no answer within {} s", STEP.as_secs()),
    }
}

fn exporter(conn: &Connection) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, EXPORTER_LABEL, b"")
        .map_err(|_| anyhow::anyhow!("no keying material from TLS"))?;
    Ok(out)
}

fn mac(key: &[u8], side: &[u8], exporter: &[u8]) -> Vec<u8> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(side);
    ctx.update(exporter);
    ctx.sign().as_ref().to_vec()
}

fn mac_ok(key: &[u8], side: &[u8], exporter: &[u8], tag: &[u8]) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut data = side.to_vec();
    data.extend_from_slice(exporter);
    hmac::verify(&key, &data, tag).is_ok()
}

/// The viewer's first message.
pub async fn send_hello(tx: &mut FramedSend, hello: LanHello) -> Result<()> {
    tx.send(&message(Msg::Hello(hello))).await
}

/// The agent's first read.
pub async fn receive_hello(rx: &mut FramedRecv) -> Result<LanHello> {
    match receive(rx).await? {
        Msg::Hello(hello) => Ok(hello),
        _ => bail!("the viewer did not introduce itself"),
    }
}

/// The agent's side, after [`receive_hello`]: `Some(index)` of the secret the
/// viewer proved it knows, `None` when it knows none of them (a wrong password).
/// The caller always answers with [`send_result`]: the viewer waits for it.
pub async fn agent_exchange(
    conn: &Connection,
    tx: &mut FramedSend,
    rx: &mut FramedRecv,
    secrets: &[AgentSecret],
) -> Result<Option<usize>> {
    agent_exchange_counted(conn, tx, rx, secrets, || true).await
}

/// [`agent_exchange`] with `count`, called right before the answer that tells
/// the viewer whether its password is one of these: a viewer can read it and
/// leave without a word, so the guess must be counted by then, not at the end.
/// `false` refuses: `None` without that answer.
pub async fn agent_exchange_counted(
    conn: &Connection,
    tx: &mut FramedSend,
    rx: &mut FramedRecv,
    secrets: &[AgentSecret],
    count: impl FnOnce() -> bool,
) -> Result<Option<usize>> {
    let secrets = &secrets[..secrets.len().min(MAX_SECRETS)];
    let mut states = Vec::new();
    let mut offer = Vec::new();
    for secret in secrets {
        let (input, salt, iterations): (&[u8], Vec<u8>, u32) = match secret {
            AgentSecret::Plain(p) => (p.as_bytes(), Vec::new(), 0),
            AgentSecret::Derived { salt, iterations, key } => (key, salt.clone(), *iterations),
            AgentSecret::Resume(secret) => (secret, Vec::new(), 0),
        };
        let resume = matches!(secret, AgentSecret::Resume(_));
        let (state, spake) = Spake2::<Ed25519Group>::start_b(
            &Password::new(input),
            &SpakeId::new(VIEWER_SIDE),
            &SpakeId::new(AGENT_SIDE),
        );
        states.push(state);
        offer.push(LanSecret { salt, iterations, spake, resume });
    }
    tx.send(&message(Msg::Offer(LanOffer { secrets: offer }))).await?;
    let Msg::Proof(LanProof { spake }) = receive(rx).await? else { bail!("expected the viewer's proof") };
    if spake.len() != states.len() {
        bail!("the viewer's proof does not match the offer");
    }
    let exporter = exporter(conn)?;
    // A malformed message gives no key: that secret cannot be proven.
    let keys: Vec<Option<Vec<u8>>> =
        states.into_iter().zip(&spake).map(|(state, msg)| state.finish(msg).ok()).collect();
    let macs = keys
        .iter()
        .map(|k| match k {
            Some(k) => mac(k, AGENT_SIDE, &exporter),
            // Random-looking filler: the viewer cannot tell it from a real one.
            None => mac(&exporter, b"none", &exporter),
        })
        .collect();
    if !count() {
        return Ok(None);
    }
    tx.send(&message(Msg::Confirm(LanConfirm { macs }))).await?;
    let Msg::Finish(LanFinish { index, mac: tag }) = receive(rx).await? else {
        bail!("expected the viewer's answer")
    };
    let index = index as usize;
    Ok(keys
        .get(index)
        .and_then(Option::as_ref)
        .filter(|k| mac_ok(k, VIEWER_SIDE, &exporter, &tag))
        .map(|_| index))
}

/// The agent's verdict, after [`agent_exchange`].
pub async fn send_result(tx: &mut FramedSend, result: Result<(), String>) -> Result<()> {
    let (ok, message) = match result {
        Ok(()) => (true, String::new()),
        Err(m) => (false, m),
    };
    tx.send(&self::message(Msg::Result(LanResult { ok, message }))).await
}

/// The viewer's side, after [`send_hello`]: `Ok(true)` when this computer
/// proved it knows `password` (and so did the viewer), then the agent's
/// verdict; `Ok(false)` when none of its passwords is this one, or it is not the
/// computer it claims to be (the two cannot be told apart, by design).
pub async fn viewer_exchange(
    conn: &Connection,
    tx: &mut FramedSend,
    rx: &mut FramedRecv,
    password: &str,
) -> Result<Result<(), String>> {
    viewer_exchange_with(conn, tx, rx, password, None).await
}

/// [`viewer_exchange`], with the secret of a reconnection token
/// ([`resume_secret_of_token`]) for the secret the computer offers as one
/// (`LanSecret.resume`, after `LanHello.resume`).
pub async fn viewer_exchange_with(
    conn: &Connection,
    tx: &mut FramedSend,
    rx: &mut FramedRecv,
    password: &str,
    resume: Option<Vec<u8>>,
) -> Result<Result<(), String>> {
    let secrets = match receive(rx).await? {
        Msg::Offer(LanOffer { secrets }) => secrets,
        // Refused before any password (busy, too many wrong ones): nothing proven,
        // only shown.
        Msg::Result(LanResult { message, .. }) => return Ok(Err(message)),
        _ => bail!("expected the computer's offer"),
    };
    if secrets.is_empty() || secrets.len() > MAX_SECRETS {
        bail!("the computer offered {} passwords", secrets.len());
    }
    // Without a password only the secret of a token can be proven: a computer that
    // does not offer one is left before the proof (not a wrong password to it).
    if password.is_empty() && !(resume.is_some() && secrets.iter().any(|s| s.resume)) {
        return Ok(Err(NOTHING_TO_PROVE.into()));
    }
    let no_password = password.is_empty();
    // PBKDF2 takes a fraction of a second each: off the runtime's threads.
    let password = password.to_string();
    // The password goes into one plain secret only, the first: a computer offers
    // one (its temporary password, first), so each more one would only be
    // another guess at the password for a device announcing itself as the
    // computer with its own key (the others get a random input below).
    let first_plain = secrets.iter().position(|s| !s.resume && s.salt.is_empty());
    let salts: Vec<(Vec<u8>, u32, bool, bool)> = secrets
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let plain_more = !s.resume && s.salt.is_empty() && Some(i) != first_plain;
            (s.salt.clone(), s.iterations, s.resume, plain_more)
        })
        .collect();
    let inputs: Vec<Option<Vec<u8>>> = tokio::task::spawn_blocking(move || {
        salts
            .iter()
            .map(|(salt, iterations, is_resume, plain_more)| match (*is_resume, salt.is_empty()) {
                // Without a token: a random input below, as for a secret it cannot derive.
                (true, _) => resume.clone(),
                // No password (a token alone): never "" as a secret, which anyone
                // on the network could offer and prove (an impostor). A random
                // input below instead.
                (false, _) if no_password => None,
                // A plain secret after the first: a random input below.
                (false, true) if *plain_more => None,
                (false, true) => Some(password.as_bytes().to_vec()),
                (false, false) => nuvira_secret::derive(&password, salt, *iterations).map(|k| k.to_vec()),
            })
            .collect()
    })
    .await
    .context("password derivation")?;
    let mut states = Vec::new();
    let mut proof = Vec::new();
    for input in &inputs {
        // A secret this side cannot derive (parameters out of range) still gets a
        // message, from a random password, so that the order is kept.
        let random;
        let input: &[u8] = match input {
            Some(i) => i,
            None => {
                random = nuvira_secret::random_password();
                random.as_bytes()
            }
        };
        let (state, spake) = Spake2::<Ed25519Group>::start_a(
            &Password::new(input),
            &SpakeId::new(VIEWER_SIDE),
            &SpakeId::new(AGENT_SIDE),
        );
        states.push(state);
        proof.push(spake);
    }
    let keys: Vec<Option<Vec<u8>>> =
        states.into_iter().zip(&secrets).map(|(state, s)| state.finish(&s.spake).ok()).collect();
    tx.send(&message(Msg::Proof(LanProof { spake: proof }))).await?;
    let macs = match receive(rx).await? {
        Msg::Confirm(LanConfirm { macs }) => macs,
        // Refused meanwhile: too many wrong passwords from attempts side by side.
        Msg::Result(LanResult { message, .. }) => return Ok(Err(message)),
        _ => bail!("expected the computer's confirmation"),
    };
    let exporter = exporter(conn)?;
    // Without a password only a token's secret counts (the inputs of the others
    // are random anyway).
    let found = keys.iter().zip(&macs).zip(&secrets).position(|((k, tag), s)| {
        (s.resume || !no_password) && k.as_ref().is_some_and(|k| mac_ok(k, AGENT_SIDE, &exporter, tag))
    });
    // The index of the secret that matched stays in `LanFinish`: the agent (also
    // of 0.99.17) checks the viewer's confirmation with that secret's key only.
    // It tells a device that guessed several passwords which guess was right,
    // but a match itself already shows (the exchange goes on), and the guesses
    // with the password are one plain secret and the derived ones (see
    // `first_plain` above); the viewer dials only the key it knows for the
    // computer when that is announced (`LanTry` in the viewer).
    // Answered also when nothing matched, so that the computer counts a wrong
    // password; its verdict is then not trusted (it proved nothing), only read.
    let finish = match found {
        Some(index) => {
            let key = keys[index].as_ref().expect("found");
            LanFinish { index: index as u32, mac: mac(key, VIEWER_SIDE, &exporter) }
        }
        None => LanFinish { index: u32::MAX, mac: Vec::new() },
    };
    tx.send(&message(Msg::Finish(finish))).await?;
    let verdict = receive(rx).await;
    if found.is_none() {
        return Ok(Err(String::new()));
    }
    match verdict? {
        Msg::Result(LanResult { ok: true, .. }) => Ok(Ok(())),
        Msg::Result(LanResult { message, .. }) => Ok(Err(message)),
        _ => bail!("expected the computer's answer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(name: &str) -> Identity {
        let dir = std::env::temp_dir().join(format!("nuvira-lan-{}-{name}", std::process::id()));
        Identity::load_or_create(&dir.join("device.key")).unwrap()
    }

    /// A listener on a given port: the port is not taken from the listener that
    /// holds it, and is free again once that one is gone.
    #[tokio::test]
    async fn a_listener_on_the_port_of_the_one_before() {
        let id = identity("port");
        let first = listener(&id).unwrap();
        let port = first.local_addr().unwrap().port();
        assert!(listener_on(&id, port).is_err(), "in use");
        first.close(0u32.into(), b"");
        drop(first);
        // The socket goes with the endpoint's driver, a moment later.
        let mut again = None;
        for _ in 0..50 {
            if let Ok(e) = listener_on(&id, port) {
                again = Some(e);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(again.expect("free again").local_addr().unwrap().port(), port);
    }

    /// One connection: the agent offers `secrets`, the viewer types `password`.
    async fn exchange(
        agent: &Identity,
        viewer: &Identity,
        announced: PublicKey,
        secrets: Vec<AgentSecret>,
        password: &str,
    ) -> Result<(Option<usize>, Result<(), String>)> {
        exchange_with(agent, viewer, announced, secrets, password, None).await
    }

    /// What [`exchange_with`] gives for the agent's side when the viewer left the
    /// exchange before its proof (nothing proven, nothing counted).
    const LEFT: Option<usize> = Some(usize::MAX);

    /// [`exchange`], the viewer holding reconnection token `token`.
    async fn exchange_with(
        agent: &Identity,
        viewer: &Identity,
        announced: PublicKey,
        secrets: Vec<AgentSecret>,
        password: &str,
        token: Option<&str>,
    ) -> Result<(Option<usize>, Result<(), String>)> {
        let endpoint = listener(agent)?;
        let port = endpoint.local_addr()?.port();
        let agent_side = tokio::spawn(async move {
            let conn = endpoint.accept().await.context("no connection")?.await?;
            assert!(peer_key(&conn).is_some());
            let (send, recv) = conn.accept_bi().await?;
            let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
            let hello = receive_hello(&mut rx).await?;
            assert_eq!(hello.viewer_id, "123456789");
            // The viewer may leave before its proof ([`NOTHING_TO_PROVE`]).
            let Ok(proved) = agent_exchange(&conn, &mut tx, &mut rx, &secrets).await else {
                return anyhow::Ok(LEFT);
            };
            let verdict = proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".to_string());
            send_result(&mut tx, verdict).await?;
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            anyhow::Ok(proved)
        });
        let addrs = [SocketAddr::from(([127, 0, 0, 1], port))];
        let conn = connect(viewer, &addrs, announced).await?;
        let (send, recv) = conn.open_bi().await?;
        let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
        let hello = LanHello { viewer_id: "123456789".into(), resume: token.is_some(), ..Default::default() };
        send_hello(&mut tx, hello).await?;
        let resume = token.map(resume_secret_of_token);
        let verdict = viewer_exchange_with(&conn, &mut tx, &mut rx, password, resume).await?;
        conn.close(0u32.into(), b"done");
        Ok((agent_side.await??, verdict))
    }

    fn secrets() -> Vec<AgentSecret> {
        let stored = nuvira_secret::hash("Permanent-Pass-7");
        let d = nuvira_secret::derived(&stored).unwrap();
        vec![
            AgentSecret::Plain("k7m2xq9d".into()),
            AgentSecret::Derived { salt: d.salt, iterations: d.iterations, key: d.key },
        ]
    }

    #[tokio::test]
    async fn the_password_proves_both_sides() {
        let (agent, viewer) = (identity("agent"), identity("viewer"));
        let key = *agent.public_key();
        // The temporary password, then the permanent one.
        let (proved, verdict) = exchange(&agent, &viewer, key, secrets(), "k7m2xq9d").await.unwrap();
        assert_eq!((proved, verdict), (Some(0), Ok(())));
        let (proved, verdict) = exchange(&agent, &viewer, key, secrets(), "Permanent-Pass-7").await.unwrap();
        assert_eq!((proved, verdict), (Some(1), Ok(())));
        // A wrong password proves nothing, on either side.
        let (proved, verdict) = exchange(&agent, &viewer, key, secrets(), "k7m2xq9e").await.unwrap();
        assert_eq!((proved, verdict), (None, Err(String::new())));
    }

    /// The secret of a reconnection token: the agent keeps it from when it issued
    /// the token, the viewer derives it from the token; it proves the exchange
    /// with a password that is no longer right (another agent's temporary one),
    /// a wrong token proves nothing, and a viewer without the token still proves
    /// its password. It is not derived from the hash the agent checks the token
    /// with (finding 3 of the review of 2026-12-18).
    #[tokio::test]
    async fn the_token_of_a_lost_session_proves_both_sides() {
        let (agent, viewer) = (identity("agent-resume"), identity("viewer-resume"));
        let key = *agent.public_key();
        let token = "5f".repeat(32);
        let hash = nuvira_secret::hex(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref());
        let secret = resume_secret_of_token(&token);
        assert_ne!(
            secret,
            hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, hash.as_bytes()), RESUME_LABEL).as_ref()
        );
        assert_ne!(secret, hash.as_bytes());
        let with_token = || {
            let mut s = secrets();
            s.push(AgentSecret::Resume(secret.clone()));
            s
        };
        let (proved, verdict) =
            exchange_with(&agent, &viewer, key, with_token(), "old-temp-1", Some(&token)).await.unwrap();
        assert_eq!((proved, verdict), (Some(2), Ok(())));
        let wrong = "6a".repeat(32);
        let (proved, verdict) =
            exchange_with(&agent, &viewer, key, with_token(), "old-temp-1", Some(&wrong)).await.unwrap();
        assert_eq!((proved, verdict), (None, Err(String::new())));
        let (proved, verdict) = exchange(&agent, &viewer, key, with_token(), "k7m2xq9d").await.unwrap();
        assert_eq!((proved, verdict), (Some(0), Ok(())));
        // The token alone (no password: a session let in with a support ticket).
        let (proved, verdict) =
            exchange_with(&agent, &viewer, key, with_token(), "", Some(&token)).await.unwrap();
        assert_eq!((proved, verdict), (Some(2), Ok(())));
    }

    /// A viewer without a password (only a token) against a device that announces
    /// itself as the computer with its own key and offers the empty password (or
    /// something marked as a token's secret): it never gets in. With nothing
    /// marked as a token's secret the viewer leaves before its proof (no
    /// wrong password counted anywhere); otherwise nothing matches, also where
    /// the agent offers "" and the viewer has "" (finding 1 of the review of
    /// 2026-12-18: "" was used as the SPAKE2 input of every plain secret).
    #[tokio::test]
    async fn an_impostor_offering_the_empty_password_gets_nowhere() {
        let (impostor, viewer) = (identity("impostor-empty"), identity("viewer-empty"));
        let key = *impostor.public_key();
        let token = "7e".repeat(32);
        let empty = || {
            let d = nuvira_secret::derived(&nuvira_secret::hash("")).unwrap();
            vec![
                AgentSecret::Plain(String::new()),
                AgentSecret::Derived { salt: d.salt, iterations: d.iterations, key: d.key },
            ]
        };
        // Nothing marked as a token's secret: left before the proof.
        let (proved, verdict) =
            exchange_with(&impostor, &viewer, key, empty(), "", Some(&token)).await.unwrap();
        assert_eq!((proved, verdict), (LEFT, Err(NOTHING_TO_PROVE.into())));
        // Without a token either.
        let (proved, verdict) = exchange(&impostor, &viewer, key, empty(), "").await.unwrap();
        assert_eq!((proved, verdict), (LEFT, Err(NOTHING_TO_PROVE.into())));
        // A token's secret it cannot know (also "" as one): nothing proven, and
        // "" offered as a password no longer matches the viewer's empty one.
        for fake in [Vec::new(), b"guess".to_vec()] {
            let mut offer = empty();
            offer.push(AgentSecret::Resume(fake));
            let (proved, verdict) =
                exchange_with(&impostor, &viewer, key, offer, "", Some(&token)).await.unwrap();
            assert_eq!((proved, verdict), (None, Err(String::new())));
        }
    }

    /// A device announcing itself as the computer with its own key offers
    /// several plain secrets, each a guess at the password: only the first one
    /// gets the password, so a guess in another place never matches (one guess
    /// per exchange instead of up to [`MAX_SECRETS`]). The real computer offers
    /// its temporary password first and is not affected.
    #[tokio::test]
    async fn only_the_first_plain_secret_gets_the_password() {
        let (impostor, viewer) = (identity("impostor-guesses"), identity("viewer-guesses"));
        let key = *impostor.public_key();
        let guesses = |at: usize| {
            let mut offer: Vec<AgentSecret> =
                (0..MAX_SECRETS).map(|i| AgentSecret::Plain(format!("guess-{i}"))).collect();
            offer[at] = AgentSecret::Plain("k7m2xq9d".into());
            offer
        };
        for at in 1..MAX_SECRETS {
            let (proved, verdict) = exchange(&impostor, &viewer, key, guesses(at), "k7m2xq9d").await.unwrap();
            assert_eq!((proved, verdict), (None, Err(String::new())), "guess at {at}");
        }
        let (proved, verdict) = exchange(&impostor, &viewer, key, guesses(0), "k7m2xq9d").await.unwrap();
        assert_eq!((proved, verdict), (Some(0), Ok(())), "the first plain secret");
        // After a derived one, the first plain one still counts.
        let mut offer = secrets();
        offer.reverse();
        let (proved, verdict) = exchange(&impostor, &viewer, key, offer, "k7m2xq9d").await.unwrap();
        assert_eq!((proved, verdict), (Some(1), Ok(())));
    }

    /// An impostor on the network announces its own key, takes the viewer's
    /// connection and opens one of its own to the real computer, passing every
    /// message on: the two TLS sessions differ, so no confirmation checks.
    #[tokio::test]
    async fn a_relay_in_the_middle_gets_nowhere() {
        let (agent, viewer, impostor) = (identity("agent3"), identity("viewer3"), identity("impostor3"));
        let real = listener(&agent).unwrap();
        let real_port = real.local_addr().unwrap().port();
        let agent_key = *agent.public_key();
        let agent_side = tokio::spawn(async move {
            let conn = real.accept().await.context("no connection")?.await?;
            let (send, recv) = conn.accept_bi().await?;
            let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
            receive_hello(&mut rx).await?;
            let proved = agent_exchange(&conn, &mut tx, &mut rx, &secrets()).await?;
            send_result(&mut tx, proved.map(|_| ()).ok_or_else(|| "@agent.wrong_password".into())).await?;
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            anyhow::Ok(proved)
        });
        let fake = listener(&impostor).unwrap();
        let fake_port = fake.local_addr().unwrap().port();
        let fake_key = *impostor.public_key();
        let middle = tokio::spawn(async move {
            let from_viewer = fake.accept().await.context("no connection")?.await?;
            let (vs, vr) = from_viewer.accept_bi().await?;
            let (mut v_tx, mut v_rx) = (FramedSend::new(vs), FramedRecv::new(vr));
            let to_agent =
                connect(&impostor, &[SocketAddr::from(([127, 0, 0, 1], real_port))], agent_key).await?;
            let (as_, ar) = to_agent.open_bi().await?;
            let (mut a_tx, mut a_rx) = (FramedSend::new(as_), FramedRecv::new(ar));
            // hello, offer, proof, confirm, finish, result: each passed on as it is.
            for turn in 0..6 {
                let (from, to) = if turn % 2 == 0 { (&mut v_rx, &mut a_tx) } else { (&mut a_rx, &mut v_tx) };
                let Some(m) = from.recv::<LanMessage>().await? else { break };
                to.send(&m).await?;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), from_viewer.closed()).await;
            anyhow::Ok(())
        });
        let conn =
            connect(&viewer, &[SocketAddr::from(([127, 0, 0, 1], fake_port))], fake_key).await.unwrap();
        let (send, recv) = conn.open_bi().await.unwrap();
        let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
        send_hello(&mut tx, LanHello { viewer_id: "123456789".into(), ..Default::default() }).await.unwrap();
        // The right password, through the impostor: refused on both sides.
        let verdict = viewer_exchange(&conn, &mut tx, &mut rx, "k7m2xq9d").await.unwrap();
        assert_eq!(verdict, Err(String::new()));
        conn.close(0u32.into(), b"done");
        assert_eq!(agent_side.await.unwrap().unwrap(), None);
        let _ = middle.await;
    }

    #[tokio::test]
    async fn another_key_is_refused() {
        let (agent, viewer, other) = (identity("agent2"), identity("viewer2"), identity("other2"));
        // The announcement named another key: the TLS handshake fails.
        assert!(exchange(&agent, &viewer, *other.public_key(), secrets(), "k7m2xq9d").await.is_err());
    }

    /// An agent that refuses the connection before its handshake (one that is
    /// leaving) is told apart from one that does not answer: [`Refused`].
    #[tokio::test]
    async fn a_refusal_before_the_handshake_is_told_apart() {
        let (agent, viewer) = (identity("agent-refuses"), identity("viewer-refused"));
        let endpoint = listener(&agent).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        // As the agent that is leaving (`lan::accept` there): every one refused.
        let refusing = {
            let endpoint = endpoint.clone();
            tokio::spawn(async move {
                while let Some(incoming) = endpoint.accept().await {
                    incoming.refuse();
                }
            })
        };
        let addrs = [SocketAddr::from(([127, 0, 0, 1], port))];
        // From one socket (`Dialer`), as the viewer dials a place: the first
        // attempt of a new socket waited for QUIC's repetition (~1 s) on the
        // NUC, as if its first datagram were held back (an antivirus looking at
        // the new flow?); the next ones from it are refused at once.
        let dialer = Dialer::new(&viewer, *agent.public_key()).unwrap();
        let e = dialer.connect(&addrs, None).await.unwrap_err();
        assert!(e.downcast_ref::<Refused>().is_some(), "{e:#}");
        assert!(format!("{e:#}").starts_with("the computer did not answer on the local network"));
        let t = std::time::Instant::now();
        let e = dialer.connect(&addrs, None).await.unwrap_err();
        assert!(e.downcast_ref::<Refused>().is_some(), "{e:#}");
        assert!(t.elapsed() < Duration::from_millis(900), "the next one at once: {:?}", t.elapsed());
        endpoint.close(0u32.into(), b"");
        refusing.await.unwrap();
        // Nobody listening there: not a refusal.
        let silent = listener(&agent).unwrap();
        let addrs = [silent.local_addr().map(|a| SocketAddr::from(([127, 0, 0, 1], a.port()))).unwrap()];
        let dialer = Dialer::new(&viewer, *agent.public_key()).unwrap();
        let e = tokio::time::timeout(Duration::from_secs(7), dialer.connect(&addrs, None))
            .await
            .unwrap()
            .unwrap_err();
        assert!(e.downcast_ref::<Refused>().is_none(), "{e:#}");
    }
}
