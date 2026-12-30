//! The server the app talks to, as the person sees it: whether a typed address
//! is one ([`valid_address`]), whether it answers ([`probe`]), and what to tell
//! the person when talking to it failed ([`reason`]).
//!
//! The errors of the network and of the operating system ("failed to lookup
//! address information: No address associated with hostname") never reach the
//! screen: they become one of the `@net.*` message keys, which say what to
//! check; the raw text stays in the log.

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use nuvira_transport::signal;
use tracing::info;

/// The server's name was not found (DNS), or there is no network to ask.
pub const DNS: &str = "@net.dns";
/// No network at all on the phone.
pub const OFFLINE: &str = "@net.offline";
/// The server's computer answers, but nothing takes connections on that port.
pub const REFUSED: &str = "@net.refused";
/// No route to the server.
pub const UNREACHABLE: &str = "@net.unreachable";
/// No answer in time.
pub const TIMEOUT: &str = "@net.timeout";
/// The server's certificate is not the one this phone knows.
pub const TLS: &str = "@net.tls";
/// The connection was there and dropped.
pub const LOST: &str = "@net.lost";
/// The server answered, with an error that is not one of its message keys.
pub const SERVER_ERROR: &str = "@net.server_error";
/// Anything else while connecting to the server.
pub const FAILED: &str = "@net.failed";

/// What to tell the person about `e`: a message key of the server or of the core
/// when it carries one ("@server.blocked", "@err.login_required"), the kind of
/// network failure otherwise, `fallback` when it is none of those.
pub fn reason(e: &anyhow::Error, fallback: &str) -> String {
    if let Some(key) = carried_key(e) {
        return key;
    }
    kind(e).unwrap_or(fallback).to_string()
}

/// A message key in the chain: the error itself, or the server's refusal that
/// quotes one ("the server refuses the registration: @server.blocked").
fn carried_key(e: &anyhow::Error) -> Option<String> {
    for cause in e.chain() {
        let text = cause.to_string();
        if text.starts_with('@') && !text.contains(char::is_whitespace) {
            return Some(text);
        }
        if let Some((_, key)) = text.rsplit_once(": @")
            && !key.is_empty()
            && !key.contains(char::is_whitespace)
        {
            return Some(format!("@{key}"));
        }
    }
    None
}

/// The kind of network failure, from the errors in the chain and their text.
fn kind(e: &anyhow::Error) -> Option<&'static str> {
    for cause in e.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>()
            && let Some(key) = io_kind(io.kind())
        {
            return Some(key);
        }
        match cause.downcast_ref::<quinn::ConnectionError>() {
            Some(quinn::ConnectionError::TimedOut) => return Some(TIMEOUT),
            Some(quinn::ConnectionError::Reset | quinn::ConnectionError::ConnectionClosed(_)) => {
                return Some(LOST);
            }
            _ => {}
        }
    }
    text_kind(&format!("{e:#}"))
}

fn io_kind(kind: ErrorKind) -> Option<&'static str> {
    Some(match kind {
        ErrorKind::ConnectionRefused => REFUSED,
        ErrorKind::TimedOut => TIMEOUT,
        ErrorKind::NetworkUnreachable | ErrorKind::NetworkDown => OFFLINE,
        ErrorKind::HostUnreachable | ErrorKind::AddrNotAvailable => UNREACHABLE,
        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe => LOST,
        _ => return None,
    })
}

/// By the words of the message, in the order that matters: a name not found is
/// told as such even when a timeout followed it.
fn text_kind(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    if has(&[
        "failed to lookup address",
        "no address associated",
        "name or service not known",
        "nodename nor servname",
        "no such host",
        "name resolution",
        "invalid address",
        "dns error",
    ]) {
        Some(DNS)
    } else if has(&["certificate", "fingerprint differs", "tls", "handshake failed"]) {
        Some(TLS)
    } else if has(&[
        "network is unreachable",
        "network unreachable",
        "network is down",
        "os error 101",
        "os error 10051",
    ]) {
        Some(OFFLINE)
    } else if has(&[
        "connection refused",
        "actively refused",
        "os error 111",
        "os error 61",
        "os error 10061",
    ]) {
        Some(REFUSED)
    } else if has(&[
        "no route to host",
        "host is unreachable",
        "host unreachable",
        "os error 113",
        "os error 65",
    ]) {
        Some(UNREACHABLE)
    } else if has(&["timed out", "no answer", "does not answer", "deadline has elapsed"]) {
        Some(TIMEOUT)
    } else if has(&[
        "connection with the server lost",
        "tunnel closed",
        "closed the connection",
        "connection reset",
        "reset by peer",
        "broken pipe",
        "connection lost",
    ]) {
        Some(LOST)
    } else if has(&["the server refuses", "unexpected answer"]) {
        Some(SERVER_ERROR)
    } else {
        None
    }
}

/// Whether `server` is written as a server address: empty (the public server), a
/// host name, an IPv4 address or an IPv6 one (in brackets when a port follows),
/// with an optional port from 1 to 65535. As the desktop app, no scheme
/// ("https://") and no path. Says nothing about whether it exists.
pub fn valid_address(server: &str) -> bool {
    let server = server.trim();
    if server.is_empty() {
        return true;
    }
    if server.len() > 261 {
        return false;
    }
    // A bare IPv6 address (no port), as the desktop app takes it.
    if server.parse::<Ipv6Addr>().is_ok() {
        return true;
    }
    let (host, port) = if let Some(rest) = server.strip_prefix('[') {
        let Some((inside, after)) = rest.split_once(']') else { return false };
        if inside.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        match after {
            "" => return true,
            _ => match after.strip_prefix(':') {
                Some(port) => (None, Some(port)),
                None => return false,
            },
        }
    } else {
        match server.rsplit_once(':') {
            Some((host, port)) => (Some(host), Some(port)),
            None => (Some(server), None),
        }
    };
    if let Some(port) = port
        && !(port.len() <= 5
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p > 0))
    {
        return false;
    }
    host.is_none_or(valid_host)
}

/// A host name of letters, digits and dashes in dot-separated labels, or an IPv4
/// address (a name of digits and dots alone must be one).
fn valid_host(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.is_empty() || name.len() > 253 {
        return false;
    }
    if name.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return name.parse::<IpAddr>().is_ok();
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    })
}

/// How long the check of a server may take, name lookup included.
const PROBE_LOOKUP: Duration = Duration::from_secs(4);
const PROBE_CONNECT: Duration = Duration::from_secs(4);

/// Whether the server answers, without registering anything on it: its name is
/// looked up, then a QUIC packet (the server answers any with its versions) and
/// its WebSocket on the same port (what the apps use where UDP is blocked) are
/// tried together; either answer is enough. A port that takes TCP connections but
/// is not a NuviraHub server does not count. The reason (a `@net.*` key) when it
/// does not answer.
pub async fn probe(server_name: &str) -> Result<(), String> {
    let name = signal::server_or_public(server_name.trim()).to_string();
    let lookup_name = name.clone();
    let lookup = tokio::task::spawn_blocking(move || {
        nuvira_transport::resolve_addr(&lookup_name, signal::DEFAULT_PORT)
    });
    let addr: SocketAddr = match tokio::time::timeout(PROBE_LOOKUP, lookup).await {
        Ok(Ok(Ok(addr))) => addr,
        Ok(Ok(Err(e))) => {
            info!("server check: {name}: {e:#}");
            return Err(reason(&e, DNS));
        }
        Ok(Err(e)) => return Err(reason(&anyhow::Error::from(e), FAILED)),
        Err(_) => {
            info!("server check: {name}: name lookup timed out");
            return Err(DNS.into());
        }
    };
    let udp = tokio::time::timeout(PROBE_CONNECT, signal::udp_answers(addr));
    let url = nuvira_transport::ws::default_url(&name, addr);
    let ws = tokio::time::timeout(PROBE_CONNECT, nuvira_transport::ws::WsSocket::connect(&url, addr));
    let (udp, ws) = tokio::join!(udp, ws);
    if udp == Ok(true) {
        return Ok(());
    }
    // Networks that let only web sites through: port 443, if the server has it.
    if !matches!(ws, Ok(Ok(_)))
        && let Some(tls) = nuvira_transport::ws::tls_url(&url)
        && let Ok(Ok(_)) =
            tokio::time::timeout(PROBE_CONNECT, nuvira_transport::ws::WsSocket::connect(&tls, addr)).await
    {
        return Ok(());
    }
    match ws {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => {
            info!("server check: {name} ({addr}): no QUIC answer; {e:#}");
            Err(reason(&e, FAILED))
        }
        Err(_) => {
            info!("server check: {name} ({addr}): no answer in {} s", PROBE_CONNECT.as_secs());
            Err(TIMEOUT.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, anyhow};

    fn io(kind: ErrorKind, text: &str) -> anyhow::Error {
        anyhow::Error::from(std::io::Error::new(kind, text.to_string()))
    }

    #[test]
    fn os_errors_become_keys() {
        // As the realme showed it (Android, 2026-12-22).
        let android =
            io(ErrorKind::Other, "failed to lookup address information: No address associated with hostname");
        assert_eq!(reason(&android, FAILED), DNS);
        let mac = io(
            ErrorKind::Other,
            "failed to lookup address information: nodename nor servname provided, or not known",
        );
        assert_eq!(reason(&mac, FAILED), DNS);
        let windows = io(ErrorKind::Other, "No such host is known. (os error 11001)");
        assert_eq!(reason(&windows, FAILED), DNS);
        assert_eq!(reason(&anyhow!("invalid address: nowhere"), FAILED), DNS);

        assert_eq!(
            reason(&io(ErrorKind::ConnectionRefused, "Connection refused (os error 111)"), FAILED),
            REFUSED
        );
        assert_eq!(reason(&io(ErrorKind::TimedOut, "x"), FAILED), TIMEOUT);
        assert_eq!(reason(&io(ErrorKind::NetworkUnreachable, "x"), FAILED), OFFLINE);
        assert_eq!(reason(&io(ErrorKind::HostUnreachable, "x"), FAILED), UNREACHABLE);
        assert_eq!(reason(&io(ErrorKind::ConnectionReset, "x"), FAILED), LOST);
        // Flattened into text on the way (anyhow!("{e:#}")).
        assert_eq!(reason(&anyhow!("connecting: Network is unreachable (os error 101)"), FAILED), OFFLINE);
        assert_eq!(reason(&anyhow!("ws://x:21116/ws: connection refused"), FAILED), REFUSED);
        assert_eq!(reason(&anyhow!("No route to host (os error 113)"), FAILED), UNREACHABLE);
    }

    #[test]
    fn transport_errors_become_keys() {
        let wrapped = Err::<(), _>(quinn::ConnectionError::TimedOut)
            .context("connecting to nuvira-server 1.2.3.4:21116")
            .unwrap_err();
        assert_eq!(reason(&wrapped, FAILED), TIMEOUT);
        assert_eq!(reason(&anyhow!("ws://h:21116/ws: timed out"), FAILED), TIMEOUT);
        assert_eq!(reason(&anyhow!("the server does not answer"), FAILED), TIMEOUT);
        assert_eq!(reason(&anyhow!("connection with the server lost"), FAILED), LOST);
        assert_eq!(reason(&anyhow!("WebSocket tunnel closed"), FAILED), LOST);
        assert_eq!(
            reason(
                &anyhow!(
                    "connecting: invalid peer certificate: certificate fingerprint differs from the expected one"
                ),
                FAILED
            ),
            TLS
        );
        assert_eq!(reason(&anyhow!("unexpected answer to the registration: None"), FAILED), SERVER_ERROR);
    }

    #[test]
    fn message_keys_are_kept() {
        assert_eq!(reason(&anyhow!("@err.login_required"), FAILED), "@err.login_required");
        assert_eq!(reason(&anyhow!("@server.denied").context("request"), FAILED), "@server.denied");
        assert_eq!(
            reason(&anyhow!("the server refuses the registration: @server.blocked"), FAILED),
            "@server.blocked"
        );
    }

    #[test]
    fn unknown_errors_get_the_fallback() {
        assert_eq!(reason(&anyhow!("too many requests"), SERVER_ERROR), SERVER_ERROR);
        assert_eq!(reason(&anyhow!("something odd"), FAILED), FAILED);
        // A refusal in words, not a key: not taken for one.
        assert_eq!(
            reason(&anyhow!("the server refuses the registration: banned for now"), FAILED),
            SERVER_ERROR
        );
    }

    #[test]
    fn every_key_has_a_text() {
        let en: serde_json::Value = serde_json::from_str(include_str!("../../i18n/locales/en.json")).unwrap();
        for key in [DNS, OFFLINE, REFUSED, UNREACHABLE, TIMEOUT, TLS, LOST, SERVER_ERROR, FAILED] {
            assert!(en[&key[1..]].is_string(), "{key} has no text");
        }
    }

    #[test]
    fn server_addresses() {
        for ok in [
            "",
            "  ",
            "connect.nuvirahub.dev",
            "nuvira.alexbn.ddns.net:21116",
            "NAS",
            "my-server.local",
            "192.168.178.12",
            "192.168.178.12:21116",
            "::1",
            "2001:db8::1",
            "[2001:db8::1]",
            "[2001:db8::1]:21116",
            "server.example.com.",
            "xn--bcher-kva.example",
        ] {
            assert!(valid_address(ok), "{ok:?} should be valid");
        }
        for bad in [
            "asdfg qwerty",
            "https://connect.nuvirahub.dev",
            "connect.nuvirahub.dev/path",
            "server:0",
            "server:65536",
            "server:abc",
            "server:",
            ":21116",
            "-server",
            "server-.example",
            "a..b",
            "1.2.3",
            "999.1.1.1",
            "[2001:db8::1",
            "[nothost]:1",
            "[::1]x",
            "server_name",
            "àèìòù",
            "a:b:c",
        ] {
            assert!(!valid_address(bad), "{bad:?} should be invalid");
        }
        let long_label = format!("{}.com", "a".repeat(64));
        assert!(!valid_address(&long_label));
    }

    #[tokio::test]
    async fn probe_tells_why() {
        // A name that cannot exist (.invalid, RFC 6761).
        assert_eq!(probe("nowhere.invalid").await, Err(DNS.to_string()));
        // A port nobody listens on, on this computer: refused over TCP, no QUIC answer.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert_eq!(probe(&free.to_string()).await, Err(REFUSED.to_string()));
        // Something that takes TCP connections but is no NuviraHub server.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                drop(tcp);
            }
        });
        // The handshake fails, or the connection is reset by the close (Linux, CI).
        let got = probe(&addr.to_string()).await;
        assert!(got == Err(FAILED.to_string()) || got == Err(LOST.to_string()), "{got:?}");
        // A QUIC server: it answers the probe with its versions.
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((_, from)) = udp.recv_from(&mut buf).await {
                let negotiation = [0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
                let _ = udp.send_to(&negotiation, from).await;
            }
        });
        assert_eq!(probe(&addr.to_string()).await, Ok(()));
    }
}
