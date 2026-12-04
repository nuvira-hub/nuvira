//! A minimal HTTP/1.1 POST (http and https, as `nuvira-update`'s GET): one
//! request, the status read back, nothing else. No proxy.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Posts `body` to `url` with `headers`; the HTTP status.
pub(crate) async fn post(url: &str, headers: &[(&str, String)], body: &[u8]) -> Result<u16> {
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("unsupported URL {url}");
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let path = if path.is_empty() { "/" } else { path };
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h).trim_matches(['[', ']']);
    let address = if authority.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
        authority.to_string()
    } else {
        format!("{authority}:{}", if tls { 443 } else { 80 })
    };
    let tcp = tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect(&address))
        .await
        .with_context(|| format!("{url}: timed out"))?
        .with_context(|| format!("connecting to {address}"))?;
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: nuvira/{}\r\nConnection: close\r\nContent-Length: {}\r\n",
        env!("CARGO_PKG_VERSION"),
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    if tls {
        let config =
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(rustls::RootCertStore::from_iter(
                    webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                ))
                .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(host.to_string())?;
        let stream = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await?;
        exchange(stream, request.as_bytes(), body, url).await
    } else {
        exchange(tcp, request.as_bytes(), body, url).await
    }
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    head: &[u8],
    body: &[u8],
    url: &str,
) -> Result<u16> {
    stream.write_all(head).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    let mut response = Vec::new();
    let mut buffer = [0u8; 1024];
    while !response.windows(2).any(|w| w == b"\r\n") {
        let n = tokio::time::timeout(TIMEOUT, stream.read(&mut buffer)).await.context("timed out")??;
        if n == 0 {
            bail!("{url}: connection closed before the response");
        }
        response.extend_from_slice(&buffer[..n]);
        if response.len() > 16 << 10 {
            bail!("{url}: response line too long");
        }
    }
    let line = String::from_utf8_lossy(&response);
    line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).context("not an HTTP response")
}
