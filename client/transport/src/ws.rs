//! Fallback for networks that block UDP: QUIC datagrams travel inside a
//! WebSocket connection to nuvira-server (ws://, or wss:// behind a reverse proxy).
//!
//! [`WsSocket`] implements quinn's abstract socket: QUIC, end-to-end encryption
//! and the relay stay the same, only the way datagrams leave changes.
//! The server treats each WebSocket connection as a virtual UDP address.
//! All traffic goes to the server: direct-path attempts towards the other device
//! are dropped (UDP does not get through on these networks anyway).

use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures_util::{SinkExt, StreamExt};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::debug;

/// Path of the WebSocket fallback on nuvira-server.
pub const PATH: &str = "/nuvira";

/// Default WebSocket URL for a server reached over UDP at `server`
/// (same port, over TCP).
pub fn default_url(server_name: &str, server: SocketAddr) -> String {
    // Host of `server_name` without the port (IPv6 too, with or without brackets).
    let host = match server_name.parse::<SocketAddr>() {
        Ok(addr) => addr.ip().to_string(),
        Err(_) => match server_name.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => h.to_string(),
            _ => server_name.trim_matches(['[', ']']).to_string(),
        },
    };
    let host = if host.contains(':') { format!("[{host}]") } else { host };
    format!("ws://{host}:{}{PATH}", server.port())
}

/// The same WebSocket as `url` over TLS on port 443, where a reverse proxy in
/// front of the server answers (deploy/README.md; the public server has one):
/// networks that let only web sites through leave that port open. `None` when
/// `url` is already `wss://`, or names the server by address or by a name without
/// dots (a computer of the local network): no certificate would hold for it.
pub fn tls_url(url: &str) -> Option<String> {
    let rest = url.strip_prefix("ws://")?;
    let authority = rest.split('/').next()?;
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() => host,
        _ => authority,
    };
    let name = host.strip_suffix('.').unwrap_or(host);
    let public = name.contains('.') && !name.contains([':', '[', '@']) && name.parse::<IpAddr>().is_err();
    public.then(|| format!("wss://{host}{PATH}"))
}

/// The authorities that vouch for a proxy's certificate: the web's (in tests also
/// the tests' own, [`test_tls`]).
fn roots() -> rustls::RootCertStore {
    #[allow(unused_mut)]
    let mut roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[cfg(test)]
    roots.add(TEST_CERT.0.clone()).expect("test certificate");
    roots
}

/// Certificate and key for "localhost".
#[cfg(test)]
static TEST_CERT: std::sync::LazyLock<(rustls::pki_types::CertificateDer<'static>, Vec<u8>)> =
    std::sync::LazyLock::new(|| {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        (cert.cert.der().to_vec().into(), cert.signing_key.serialize_der())
    });

/// The TLS side of a proxy in front of a test's server, at "localhost".
#[cfg(test)]
pub(crate) fn test_tls() -> tokio_rustls::TlsAcceptor {
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(TEST_CERT.1.clone());
    let config = rustls::ServerConfig::builder_with_provider(crate::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![TEST_CERT.0.clone()], key.into())
        .unwrap();
    Arc::new(config).into()
}

pub struct WsSocket {
    /// Address QUIC knows the server (and the relay) by: received datagrams
    /// appear to come from here, those sent here go into the tunnel.
    server: SocketAddr,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: Mutex<mpsc::Receiver<Vec<u8>>>,
}

impl fmt::Debug for WsSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsSocket").field("server", &self.server).finish()
    }
}

impl WsSocket {
    /// Opens the WebSocket connection. `server` is the address QUIC will use
    /// for the server through the tunnel.
    pub async fn connect(url: &str, server: SocketAddr) -> Result<Arc<Self>> {
        let tls = Arc::new(
            rustls::ClientConfig::builder_with_provider(crate::provider())
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots())
                .with_no_client_auth(),
        );
        let connector = tokio_tungstenite::Connector::Rustls(tls);
        let (ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async_tls_with_config(url, None, true, Some(connector)),
        )
        .await
        .with_context(|| format!("{url}: timed out"))?
        .with_context(|| format!("WebSocket connection to {url}"))?;
        debug!(url, "WebSocket tunnel open");
        let (mut sink, mut stream) = ws.split();

        let (tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(data) = out_rx.recv().await {
                if sink.send(Message::Binary(data.into())).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        });
        let (in_tx, rx) = mpsc::channel::<Vec<u8>>(1024);
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                if let Message::Binary(data) = msg {
                    // Queue full: dropped, as a UDP socket would do (QUIC retransmits).
                    let _ = in_tx.try_send(data.to_vec());
                }
            }
        });
        Ok(Arc::new(Self { server, tx, rx: Mutex::new(rx) }))
    }

    /// Sends a datagram to the server outside QUIC (binding to the relay).
    pub fn send_raw(&self, data: &[u8]) -> Result<()> {
        if self.tx.send(data.to_vec()).is_err() {
            bail!("WebSocket tunnel closed");
        }
        Ok(())
    }

    /// Next datagram from the server outside QUIC, within `timeout`.
    pub async fn recv_raw(&self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        let rx = &self.rx;
        let next = std::future::poll_fn(|cx| rx.lock().expect("tunnel").poll_recv(cx));
        match tokio::time::timeout(timeout, next).await {
            Ok(Some(data)) => Ok(Some(data)),
            Ok(None) => bail!("WebSocket tunnel closed"),
            Err(_) => Ok(None),
        }
    }
}

/// The unspecified address of `server`'s family, port 0: what the tunnel's socket
/// reports as its own.
fn local_addr_for(server: SocketAddr) -> SocketAddr {
    if server.is_ipv6() { SocketAddr::from(([0u16; 8], 0)) } else { SocketAddr::from(([0, 0, 0, 0], 0)) }
}

#[derive(Debug)]
struct AlwaysWritable;

impl UdpPoller for AlwaysWritable {
    fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncUdpSocket for WsSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        // The queue towards the tunnel has no limit: sending must never wait
        // (QUIC congestion control sets the pace).
        Box::pin(AlwaysWritable)
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        if transmit.destination != self.server {
            // Direct path towards the other device: not reachable through the tunnel.
            return Ok(());
        }
        let segment = transmit.segment_size.unwrap_or(transmit.contents.len()).max(1);
        for chunk in transmit.contents.chunks(segment) {
            self.tx.send(chunk.to_vec()).map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        }
        Ok(())
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.rx.lock().expect("tunnel");
        match rx.poll_recv(cx) {
            Poll::Ready(Some(data)) => {
                let n = data.len().min(bufs[0].len());
                bufs[0][..n].copy_from_slice(&data[..n]);
                meta[0] = RecvMeta { addr: self.server, len: n, stride: n, ecn: None, dst_ip: None };
                Poll::Ready(Ok(1))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::from(io::ErrorKind::ConnectionAborted))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        // Of the server's family: quinn refuses an IPv6 remote on an endpoint whose
        // socket says IPv4 ("invalid remote address"), and on an IPv6 one turns an
        // IPv4 remote into an IPv4-mapped address that `try_send` would not match.
        // A server name resolved to IPv6 first (a Mac on Scaleway, any network with
        // IPv6) made the WebSocket fallback fail every time.
        Ok(local_addr_for(self.server))
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_urls() {
        let a: SocketAddr = "192.168.1.10:21116".parse().unwrap();
        assert_eq!(default_url("192.168.1.10", a), "ws://192.168.1.10:21116/nuvira");
        assert_eq!(default_url("nuvira.example.it:21116", a), "ws://nuvira.example.it:21116/nuvira");
        let b: SocketAddr = "[::1]:9000".parse().unwrap();
        assert_eq!(default_url("[::1]:9000", b), "ws://[::1]:9000/nuvira");
        assert_eq!(default_url("::1", b), "ws://[::1]:9000/nuvira");
    }

    #[test]
    fn tls_urls() {
        let tls = |url| tls_url(url);
        assert_eq!(
            tls("ws://connect.nuvirahub.dev:21116/nuvira").as_deref(),
            Some("wss://connect.nuvirahub.dev/nuvira")
        );
        assert_eq!(tls("ws://nas.example.it/nuvira").as_deref(), Some("wss://nas.example.it/nuvira"));
        for none in [
            "ws://192.168.1.10:21116/nuvira",
            "ws://[::1]:9000/nuvira",
            "ws://nas:21116/nuvira",
            "wss://nuvira.example.it/nuvira",
        ] {
            assert_eq!(tls(none), None, "{none}");
        }
    }

    /// A tunnel to a server known by an IPv6 address: QUIC must accept it as the
    /// remote and send its packets into the tunnel (it used to refuse it with
    /// "invalid remote address"); the same for IPv4.
    #[tokio::test]
    async fn quic_connects_through_the_tunnel_for_both_families() {
        for server in ["[2001:db8::1]:21116", "192.0.2.1:21116"] {
            let server: SocketAddr = server.parse().unwrap();
            let (tx, mut sent) = mpsc::unbounded_channel::<Vec<u8>>();
            let (_in_tx, rx) = mpsc::channel::<Vec<u8>>(1);
            let socket = Arc::new(WsSocket { server, tx, rx: Mutex::new(rx) });
            assert_eq!(local_addr_for(server).is_ipv6(), server.is_ipv6());
            let endpoint = quinn::Endpoint::new_with_abstract_socket(
                quinn::EndpointConfig::default(),
                None,
                socket,
                Arc::new(quinn::TokioRuntime),
            )
            .unwrap();
            let tls = rustls::ClientConfig::builder_with_provider(crate::provider())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth();
            let config = quinn::ClientConfig::new(Arc::new(
                quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
            ));
            let connecting = endpoint.connect_with(config, server, "nuvira-server");
            assert!(connecting.is_ok(), "{server}: {:?}", connecting.err());
            let first = tokio::time::timeout(Duration::from_secs(5), sent.recv()).await;
            assert!(
                matches!(first, Ok(Some(ref p)) if p.len() >= 1200),
                "{server}: no Initial into the tunnel"
            );
        }
    }
}
