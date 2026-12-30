//! Session transport over QUIC.
//!
//! Every device has an Ed25519 key (see [`identity`]) that signs its TLS
//! certificate; the other side checks the key it was told about by nuvira-server
//! ([`p2p`]). The LAN prototype mode ([`connect`] without the server) can check
//! the agent's SHA-256 certificate fingerprint instead (`--fingerprint`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::FileChunk;
use prost::Message;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, RecvStream, SendStream, ServerConfig, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tracing::warn;

pub mod api;
pub mod fec;
pub mod identity;
pub mod keystore;
pub mod lan;
pub mod liveness;
pub mod nested;
pub mod p2p;
pub mod signal;
pub mod stats;
pub mod ways;
pub mod ws;

pub use quinn::{Connection, Endpoint};

/// Name of this computer, as the other side and the server show it: the Windows
/// computer name, the host name elsewhere (COMPUTERNAME exists only on Windows).
pub fn device_name() -> String {
    #[cfg(windows)]
    return std::env::var("COMPUTERNAME").unwrap_or_default();
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its whole length.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
            return String::new();
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let name = String::from_utf8_lossy(&buf[..len]);
        // The short name, without the domain ("pc.example.lan" -> "pc").
        name.split('.').next().unwrap_or_default().to_string()
    }
}

/// Protocol identifier negotiated in TLS (ALPN).
pub(crate) const ALPN: &[u8] = b"nuvira/0";

/// How nuvira-server (and its relay) is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerTransport {
    /// QUIC over UDP, the normal path.
    Udp,
    /// QUIC inside a WebSocket (ws:// or wss://) for networks that block UDP.
    WebSocket(String),
}

/// QUIC endpoint towards `server` with the given transport. With UDP the socket is
/// ready (also bound to the relay); with WebSocket the tunnel is opened.
pub(crate) async fn endpoint_for(
    transport: &ServerTransport,
    server: SocketAddr,
    udp: Option<std::net::UdpSocket>,
    server_config: Option<ServerConfig>,
) -> Result<quinn::Endpoint> {
    let runtime = Arc::new(quinn::TokioRuntime);
    match transport {
        ServerTransport::Udp => {
            let socket = match udp {
                Some(s) => s,
                None => std::net::UdpSocket::bind(if server.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" })?,
            };
            Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), server_config, socket, runtime)?)
        }
        ServerTransport::WebSocket(url) => {
            let socket = ws::WsSocket::connect(url, server).await?;
            Ok(quinn::Endpoint::new_with_abstract_socket(
                quinn::EndpointConfig::default(),
                server_config,
                socket,
                runtime,
            )?)
        }
    }
}

/// Unacknowledged data per connection (see `transport_config`).
const SEND_WINDOW: u64 = 256 * 1024;

/// Default UDP port of the LAN prototype.
pub const DEFAULT_PORT: u16 = 21500;

pub type Fingerprint = [u8; 32];

/// `host[:port]` address (IPv6 also in brackets); without a port `default_port` is used.
pub fn resolve_addr(host: &str, default_port: u16) -> Result<SocketAddr> {
    use std::net::{IpAddr, ToSocketAddrs};
    if let Ok(addr) = host.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok((ip, default_port).into());
    }
    let mut addrs =
        if host.contains(':') { host.to_socket_addrs()? } else { (host, default_port).to_socket_addrs()? };
    addrs.next().with_context(|| format!("invalid address: {host}"))
}

/// The address of `host` of the other IP family than `of` (IPv6 for an IPv4 one
/// and the other way round), with the same port: the relay's second address
/// ([`p2p::Route::relay_alt`]). `None` for an address given as an IP, a name
/// without one, or a name server slower than 2 s.
pub async fn other_family(host: &str, of: SocketAddr) -> Option<SocketAddr> {
    let host = host.trim();
    if host.parse::<SocketAddr>().is_ok() || host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name.to_string(),
        _ => host.to_string(),
    };
    let lookup = tokio::net::lookup_host((name, of.port()));
    let addrs = tokio::time::timeout(Duration::from_secs(2), lookup).await.ok()?.ok()?;
    addrs.map(p2p::canonical).find(|a| a.is_ipv6() != of.is_ipv6())
}

pub fn fingerprint_hex(fp: &Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

/// A certificate fingerprint as people write it: 64 hexadecimal digits, upper or
/// lower case, with `:` or white space anywhere between them, optionally after a
/// "sha256" (or "sha-256") label and a `:` or a space. Anything else is refused
/// (review WEB-14: other characters used to be dropped before counting, so
/// "zz <fp>" passed and "sha256:<fp>" did not). The web client has the same
/// parser (nuvira-pro `web/src/tls.rs`); both are checked against
/// `tests/fingerprint-vectors.txt`.
pub fn parse_fingerprint(text: &str) -> Result<Fingerprint> {
    const WRONG: &str = "the fingerprint must have 64 hexadecimal digits";
    let mut text = text.trim();
    for label in ["sha256", "sha-256"] {
        if let Some(rest) =
            text.get(..label.len()).filter(|l| l.eq_ignore_ascii_case(label)).map(|_| &text[label.len()..])
        {
            if !rest.starts_with(|c: char| c == ':' || c.is_ascii_whitespace()) {
                bail!(WRONG);
            }
            text = rest;
            break;
        }
    }
    let mut fp = [0u8; 32];
    let mut digits = 0;
    for c in text.chars() {
        if c == ':' || c.is_ascii_whitespace() {
            continue;
        }
        let Some(d) = c.to_digit(16) else { bail!(WRONG) };
        if digits == 64 {
            bail!(WRONG);
        }
        fp[digits / 2] |= (d as u8) << if digits % 2 == 0 { 4 } else { 0 };
        digits += 1;
    }
    if digits != 64 {
        bail!(WRONG);
    }
    Ok(fp)
}

pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// QUIC idle timeout of a session connection (agent and viewer, also switch
/// sides). An outage of a few seconds can leave the side that was sending video
/// silent for up to ~18 s after the other side's last packet: its congestion
/// window is full of packets lost in the outage, and quinn then sends nothing on
/// that connection, not even an ACK, until a backed-off loss probe (review NET-1,
/// K38). 30 s keeps such a session; the agent notices a vanished viewer sooner,
/// with [`liveness`]. QUIC takes the smaller value of the two sides, so with an
/// older peer (10 s) the session keeps 10 s.
pub const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// QUIC idle timeout of the signalling connection to nuvira-server: the server
/// notices a vanished device (presence) and the device a vanished server after
/// 10 s, as before NET-1. The server asks for 30 s and the smaller value wins.
pub const SIGNAL_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration of the session connections (see [`SESSION_IDLE_TIMEOUT`]).
pub(crate) fn session_transport_config() -> Arc<TransportConfig> {
    transport_config(SESSION_IDLE_TIMEOUT)
}

/// Configuration of the signalling connection (see [`SIGNAL_IDLE_TIMEOUT`]).
pub(crate) fn signal_transport_config() -> Arc<TransportConfig> {
    transport_config(SIGNAL_IDLE_TIMEOUT)
}

fn transport_config(idle: Duration) -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    // A packet every 2 s, so that a live connection is never silent for long.
    t.keep_alive_interval(Some(Duration::from_secs(2)));
    t.max_idle_timeout(Some(idle.try_into().expect("valid duration")));
    // GSO (several datagrams in a single send call) loses packets on loopback on
    // Windows, and after the loss the connection receives nothing more. Between two
    // PCs it works (2026-11-01: 20 sessions over Wi-Fi and cable) but gains nothing at
    // a few Mbit/s, a few hundred packets a second (8 sessions each: median 42.9 fps
    // and 34.9 ms without, 40.6 fps and 36.8 ms with): it stays off.
    t.enable_segmentation_offload(false);
    // Limited send buffer: if the network does not keep up, sending blocks early and
    // the agent skips frames instead of queueing seconds of them (adaptive bitrate does the rest).
    t.send_window(SEND_WINDOW);
    // Video as datagrams (opt-in, NUVIRA_VIDEO_FEC) keeps quinn's default datagram
    // send buffer of 1 MiB, four times this brake: in front of a slow link several
    // frames can queue at the sender (review NET-12). Not changed alone: a smaller
    // buffer cuts the queueing delay but does not pace the shards of a keyframe, so
    // it waits for a measured study together with datagram pacing (review VID-9).
    // BBR estimates bandwidth instead of halving the window at every loss: with random
    // losses (Wi-Fi, mobile networks) NewReno/Cubic drop well below the real capacity.
    if std::env::var_os("NUVIRA_CC_CUBIC").is_none() {
        t.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    }
    Arc::new(t)
}

/// Agent endpoint: accepts connections on `bind`. Also returns the certificate fingerprint.
pub fn server_endpoint(bind: SocketAddr) -> Result<(Endpoint, Fingerprint)> {
    let (config, fingerprint) = server_config()?;
    let endpoint = Endpoint::server(config, bind).with_context(|| format!("listening on {bind}"))?;
    Ok((endpoint, fingerprint))
}

/// An agent's QUIC configuration with a new self-signed certificate, and its fingerprint.
pub fn server_config() -> Result<(ServerConfig, Fingerprint)> {
    let cert = rcgen::generate_simple_self_signed(vec!["nuvira-agent".to_string()])?;
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
    let fingerprint: Fingerprint = Sha256::digest(&cert_der).into();

    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(session_transport_config());
    Ok((config, fingerprint))
}

/// Viewer connection to an agent. Without an expected fingerprint any certificate
/// is accepted (LAN tests): the fingerprint seen is then logged, so that it can be
/// compared with the one the agent prints and given with `--fingerprint` (review
/// NET-17).
pub async fn connect(addr: SocketAddr, expected: Option<Fingerprint>) -> Result<Connection> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCert { expected, provider: provider(), seen: None }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];

    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(session_transport_config());

    let bind: SocketAddr = if addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" }.parse()?;
    let mut endpoint = Endpoint::client(bind)?;
    endpoint.set_default_client_config(config);
    let conn =
        endpoint.connect(addr, "nuvira-agent")?.await.with_context(|| format!("connecting to {addr}"))?;
    if expected.is_none() {
        let seen = peer_fingerprint(&conn).map(|fp| fingerprint_hex(&fp)).unwrap_or_else(|| "unknown".into());
        warn!(
            "agent fingerprint not given: connection NOT verified (LAN tests only); {addr} has the certificate fingerprint {seen}: compare it with the agent's and pass it with --fingerprint"
        );
    }
    Ok(conn)
}

/// SHA-256 fingerprint of the certificate the other side of `conn` presented.
pub fn peer_fingerprint(conn: &Connection) -> Option<Fingerprint> {
    let certs = conn.peer_identity()?.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    Some(Sha256::digest(certs.first()?).into())
}

/// Checks the agent's certificate by comparing its SHA-256 fingerprint.
#[derive(Debug)]
pub(crate) struct PinnedCert {
    pub(crate) expected: Option<Fingerprint>,
    pub(crate) provider: Arc<CryptoProvider>,
    /// If present, the fingerprint seen is stored here (to remember it at the first connection).
    pub(crate) seen: Option<Arc<std::sync::Mutex<Option<Fingerprint>>>>,
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fingerprint: Fingerprint = Sha256::digest(end_entity).into();
        if let Some(seen) = &self.seen {
            *seen.lock().expect("fingerprint") = Some(fingerprint);
        }
        match self.expected {
            Some(expected) if fingerprint != expected => {
                Err(rustls::Error::General("certificate fingerprint differs from the expected one".into()))
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 not supported".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Sending Protobuf messages on a QUIC stream.
pub struct FramedSend {
    stream: SendStream,
}

impl FramedSend {
    pub fn new(stream: SendStream) -> Self {
        Self { stream }
    }

    pub async fn send<M: Message>(&mut self, msg: &M) -> Result<()> {
        self.stream.write_all(&nuvira_proto::framing::encode(msg)).await?;
        Ok(())
    }

    /// Closes the stream: the other side receives the end after the last message.
    pub fn finish(mut self) -> Result<()> {
        self.stream.finish()?;
        Ok(())
    }
}

/// Receiving Protobuf messages from a QUIC stream.
pub struct FramedRecv {
    stream: RecvStream,
    decoder: nuvira_proto::framing::Decoder,
    buf: Vec<u8>,
}

impl FramedRecv {
    pub fn new(stream: RecvStream) -> Self {
        Self::with_limit(stream, nuvira_proto::framing::MAX_MESSAGE_LEN)
    }

    /// Refuses messages longer than `limit` bytes instead of
    /// [`MAX_MESSAGE_LEN`](nuvira_proto::framing::MAX_MESSAGE_LEN): for streams that
    /// carry only small messages, or whose peer has not authenticated yet.
    pub fn with_limit(stream: RecvStream, limit: usize) -> Self {
        let decoder = nuvira_proto::framing::Decoder::with_limit(limit);
        Self { stream, decoder, buf: vec![0; 64 * 1024] }
    }

    /// Changes the limit for the next messages (e.g. raised once the peer has
    /// authenticated).
    pub fn set_limit(&mut self, limit: usize) {
        self.decoder.set_limit(limit);
    }

    /// Next message; `None` when the other side closes the stream after a whole
    /// message. A stream that ends inside a message is an error, not a clean end
    /// (review NET-4): the control stream and the terminal would otherwise take a
    /// peer cut off mid-message for one that finished.
    pub async fn recv<M: Message + Default>(&mut self) -> Result<Option<M>> {
        loop {
            if let Some(msg) = self.decoder.next_message()? {
                return Ok(Some(msg));
            }
            match self.stream.read(&mut self.buf).await? {
                Some(n) => self.decoder.push(&self.buf[..n]),
                None if self.decoder.is_empty() => return Ok(None),
                None => bail!("stream ended inside a message"),
            }
        }
    }
}

/// Limit for the one message that starts a stream ([`recv_one_with_limit`]):
/// `StreamOpen`, `TunnelResult` are a few dozen bytes.
pub const STREAM_HEADER_LIMIT: usize = 4 * 1024;

/// Reads exactly one framed message and nothing after it: what follows on the stream
/// is left to the caller (e.g. the raw bytes of a TCP tunnel). `None` at the end of the stream.
pub async fn recv_one<M: Message + Default>(stream: &mut RecvStream) -> Result<Option<M>> {
    recv_one_with_limit(stream, nuvira_proto::framing::MAX_MESSAGE_LEN).await
}

/// [`recv_one`] refusing a message longer than `limit` bytes.
pub async fn recv_one_with_limit<M: Message + Default>(
    stream: &mut RecvStream,
    limit: usize,
) -> Result<Option<M>> {
    // The length prefix, one byte at a time so that nothing after the message is
    // read, then parsed by prost like the framing `Decoder` does (review NET-5:
    // ten continuation bytes, or a 10th byte above the 64th bit, used to pass as
    // a short length here and are an error there).
    let mut prefix = [0u8; 10];
    let mut n = 0;
    loop {
        let mut byte = [0u8; 1];
        match stream.read(&mut byte).await? {
            Some(1) => {}
            _ if n == 0 => return Ok(None),
            _ => bail!("stream ended inside a message"),
        }
        prefix[n] = byte[0];
        n += 1;
        if byte[0] & 0x80 == 0 || n == prefix.len() {
            break;
        }
    }
    let len = prost::encoding::decode_varint(&mut &prefix[..n])
        .map_err(nuvira_proto::framing::FrameError::Decode)?;
    anyhow::ensure!(len <= limit as u64, "message too large: {len}");
    let mut body = vec![0u8; len as usize];
    stream.read_exact(&mut body).await?;
    Ok(Some(M::decode(body.as_slice())?))
}

/// Sends `data` on a new unidirectional stream: `header` (name, size, kind) then
/// the data in 256 KB chunks, as for files (`FileChunk`).
pub async fn send_stream(conn: &quinn::Connection, header: FileChunk, data: &[u8]) -> Result<()> {
    let mut tx = FramedSend::new(conn.open_uni().await?);
    tx.send(&FileChunk { size: data.len() as u64, data: Vec::new(), ..header }).await?;
    for chunk in data.chunks(256 * 1024) {
        tx.send(&FileChunk { data: chunk.to_vec(), ..Default::default() }).await?;
    }
    tx.finish()
}

/// Reads the rest of a stream whose `header` was already read: at most `limit`
/// bytes, and exactly the announced size.
pub async fn read_stream(rx: &mut FramedRecv, header: &FileChunk, limit: u64) -> Result<Vec<u8>> {
    if header.size > limit {
        bail!("{} bytes, more than the {limit} accepted", header.size);
    }
    let mut data = header.data.clone();
    while let Some(chunk) = rx.recv::<FileChunk>().await? {
        data.extend_from_slice(&chunk.data);
        if data.len() as u64 > header.size {
            bail!("more data than announced");
        }
    }
    if data.len() as u64 != header.size {
        bail!("incomplete: received {} bytes out of {}", data.len(), header.size);
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review NET-17: without `--fingerprint` the fingerprint seen is the agent's,
    /// so the one logged can be pinned.
    #[tokio::test]
    async fn unverified_connection_reports_the_agent_fingerprint() {
        let (server, fp) = server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let accept = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
        let conn = connect(addr, None).await.unwrap();
        assert_eq!(peer_fingerprint(&conn), Some(fp));
        let _agent = accept.await.unwrap();
        // The pinned connection sees the same.
        let (server, fp2) = server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let accept = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
        let conn = connect(addr, Some(fp2)).await.unwrap();
        assert_eq!(peer_fingerprint(&conn), Some(fp2));
        let _agent = accept.await.unwrap();
    }

    #[test]
    fn resolve_adds_default_port() {
        assert_eq!(resolve_addr("127.0.0.1", 9).unwrap().port(), 9);
        assert_eq!(resolve_addr("127.0.0.1:9000", 9).unwrap().port(), 9000);
        assert_eq!(resolve_addr("[::1]:9000", 9).unwrap().port(), 9000);
        assert_eq!(resolve_addr("::1", 9).unwrap().port(), 9);
    }

    #[test]
    fn fingerprint_hex_round_trip() {
        let fp: Fingerprint = core::array::from_fn(|i| i as u8 * 7);
        let hex = fingerprint_hex(&fp);
        assert_eq!(parse_fingerprint(&hex).unwrap(), fp);
        // Separators are allowed, as in fingerprints copied by hand.
        let spaced: String =
            hex.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(":");
        assert_eq!(parse_fingerprint(&spaced).unwrap(), fp);
        assert!(parse_fingerprint("abc").is_err());
    }

    /// The vectors shared with the web client's copy (nuvira-pro `web/src/tls.rs`).
    #[test]
    fn fingerprint_vectors() {
        let text = include_str!("../tests/fingerprint-vectors.txt");
        let mut hex = "";
        let mut count = (0, 0);
        for line in text.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            let (kind, input) = line.split_once('\t').expect("kind TAB input");
            if kind == "fp" {
                hex = input;
                continue;
            }
            let pairs = |sep: &str| {
                hex.as_bytes()
                    .chunks(2)
                    .map(|c| std::str::from_utf8(c).unwrap())
                    .collect::<Vec<_>>()
                    .join(sep)
            };
            let input = input
                .replace("{fp62}", &hex[..62])
                .replace("{fp:}", &pairs(":"))
                .replace("{fp-}", &pairs("-"))
                .replace("{FP }", &pairs(" ").to_uppercase())
                .replace("{FP}", &hex.to_uppercase())
                .replace("{fp}", hex)
                .replace("{}", "")
                .replace("\\t", "\t")
                .replace("\\r", "\r")
                .replace("\\n", "\n");
            let got = parse_fingerprint(&input);
            match kind {
                "ok" => {
                    assert_eq!(
                        fingerprint_hex(&got.unwrap_or_else(|e| panic!("{input:?}: {e}"))),
                        hex,
                        "{input:?}"
                    );
                    count.0 += 1;
                }
                "err" => {
                    let e = got.err().unwrap_or_else(|| panic!("{input:?} accepted"));
                    assert_eq!(e.to_string(), "the fingerprint must have 64 hexadecimal digits", "{input:?}");
                    count.1 += 1;
                }
                other => panic!("unknown kind {other:?}"),
            }
        }
        assert_eq!(hex.len(), 64);
        assert!(count.0 >= 10 && count.1 >= 20, "{count:?}");
    }
}
