//! The copy for the NuviraHub developers: one event per crash to the project's
//! GlitchTip (Sentry-compatible, `store` API), only with its own consent. No
//! Sentry SDK: a JSON event built here from the filtered report, posted with
//! the DSN's public key (made to ship inside programs: it only lets one send
//! events to that project).

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::report::Report;

/// The project `nuvira-client` on the developers' GlitchTip (nuvira-pro
/// docs/internal/56-glitchtip.md).
pub const PROJECT_DSN: &str = "https://845a9b2bf412473c9c92d65896c59279@errors.nuvirahub.dev/1";
/// Tests: another DSN (a local mock), or `off`.
pub const DSN_VAR: &str = "NUVIRA_ERROR_REPORTS_DSN";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dsn {
    /// `https://host[:port]`
    pub base: String,
    pub key: String,
    pub project: String,
}

impl Dsn {
    pub fn parse(dsn: &str) -> Option<Dsn> {
        let (scheme, rest) = dsn.trim().split_once("://")?;
        if scheme != "https" && scheme != "http" {
            return None;
        }
        let (key, rest) = rest.split_once('@')?;
        let key = key.split(':').next()?;
        let (host, project) = rest.split_once('/')?;
        let project = project.trim_end_matches('/');
        if key.is_empty()
            || host.is_empty()
            || project.is_empty()
            || !project.chars().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        Some(Dsn { base: format!("{scheme}://{host}"), key: key.to_string(), project: project.to_string() })
    }

    /// The project's, or the test's from [`DSN_VAR`] (`off`: none).
    pub fn configured() -> Option<Dsn> {
        match std::env::var(DSN_VAR) {
            Ok(v) if v.trim().eq_ignore_ascii_case("off") => None,
            Ok(v) if !v.trim().is_empty() => Dsn::parse(&v),
            _ => Dsn::parse(PROJECT_DSN),
        }
    }

    pub fn store_url(&self) -> String {
        format!("{}/api/{}/store/", self.base, self.project)
    }
}

/// The event's ID: from the report's, so that a crash sent twice is one event.
pub fn event_id(report: &Report) -> String {
    let digest =
        ring::digest::digest(&ring::digest::SHA256, format!("nuvira-project-{}", report.id).as_bytes());
    digest.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// A backtrace's frames, the outermost first (as Sentry wants them).
pub fn frames(backtrace: &str) -> Vec<Value> {
    let mut frames: Vec<Value> = Vec::new();
    for line in backtrace.lines() {
        let line = line.trim();
        if let Some(at) = line.strip_prefix("at ") {
            let Some(last) = frames.last_mut() else { continue };
            let mut parts = at.rsplitn(3, ':');
            let (col, row, file) = (parts.next(), parts.next(), parts.next());
            match (file, row.and_then(|r| r.parse::<u64>().ok()), col.and_then(|c| c.parse::<u64>().ok())) {
                (Some(file), Some(row), Some(col)) => {
                    last["filename"] = file.into();
                    last["lineno"] = row.into();
                    last["colno"] = col.into();
                }
                _ => last["filename"] = at.into(),
            }
        } else if let Some((n, function)) = line.split_once(": ")
            && n.chars().all(|c| c.is_ascii_digit())
            && !n.is_empty()
        {
            let in_app = function.starts_with("nuvira") || function.starts_with("<nuvira");
            frames.push(json!({ "function": function, "in_app": in_app }));
        }
    }
    frames.truncate(200);
    frames.reverse();
    frames
}

/// The event for GlitchTip. No user, no server name, no IP: the installation's
/// random ID only as a tag, for grouping.
pub fn event(report: &Report, installation: &str) -> Value {
    let (os_name, os_version, arch) = split_os(&report.os);
    let mut tags = json!({ "component": report.component, "os.name": os_name, "arch": arch });
    if !installation.is_empty() {
        tags["installation"] = installation.into();
    }
    json!({
        "event_id": event_id(report),
        "timestamp": report.time.max(0),
        "platform": "native",
        "level": "fatal",
        "logger": format!("nuvira.{}", report.component),
        "release": format!("nuvira@{}", report.version),
        "environment": "production",
        "server_name": "",
        "tags": tags,
        "contexts": {
            "os": { "name": os_name, "version": os_version },
            "device": { "arch": arch },
        },
        "exception": { "values": [{
            "type": "panic",
            "value": report.message.chars().take(2000).collect::<String>(),
            "mechanism": { "type": "panic", "handled": false },
            "stacktrace": { "frames": frames(&report.backtrace) },
        }]},
        "extra": {
            "location": report.location,
            "thread": report.thread,
            "uptime_s": report.uptime_s,
            "log": report.log,
        },
    })
}

/// "Windows 10.0.26300 x86_64" → ("Windows", "10.0.26300", "x86_64").
fn split_os(os: &str) -> (String, String, String) {
    let mut words: Vec<&str> = os.split_whitespace().collect();
    let arch = if words.len() > 1 { words.pop().unwrap_or_default().to_string() } else { String::new() };
    let version_at = words.iter().position(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()));
    match version_at {
        Some(i) => (words[..i].join(" "), words[i..].join(" "), arch),
        None => (words.join(" "), String::new(), arch),
    }
}

/// Posts the report's event.
pub async fn send(dsn: &Dsn, report: &Report, installation: &str) -> Result<()> {
    let body = serde_json::to_vec(&event(report, installation))?;
    let auth = format!(
        "Sentry sentry_version=7, sentry_client=nuvira/{}, sentry_key={}",
        env!("CARGO_PKG_VERSION"),
        dsn.key
    );
    let status = crate::http::post(
        &dsn.store_url(),
        &[("Content-Type", "application/json".to_string()), ("X-Sentry-Auth", auth)],
        &body,
    )
    .await
    .context("error report collector")?;
    if !(200..300).contains(&status) {
        bail!("the collector answered HTTP {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::Scrub;

    #[test]
    fn dsn() {
        let d = Dsn::parse(PROJECT_DSN).unwrap();
        assert_eq!(d.base, "https://errors.nuvirahub.dev");
        assert_eq!(d.key, "845a9b2bf412473c9c92d65896c59279");
        assert_eq!(d.store_url(), "https://errors.nuvirahub.dev/api/1/store/");
        let local = Dsn::parse("http://abc@127.0.0.1:9999/7").unwrap();
        assert_eq!(local.store_url(), "http://127.0.0.1:9999/api/7/store/");
        assert!(Dsn::parse("https://errors.nuvirahub.dev/1").is_none());
        assert!(Dsn::parse("ftp://k@h/1").is_none());
        assert!(Dsn::parse("https://k@h/x").is_none());
    }

    #[test]
    fn the_event() {
        let report = Report::parse(&crate::report::tests::sample())
            .unwrap()
            .filtered(&Scrub::with(&["mario".into()], &[]));
        let e = event(&report, "0123abcd");
        assert_eq!(e["event_id"].as_str().unwrap().len(), 32);
        assert_eq!(e["event_id"], event(&report, "other")["event_id"]);
        assert_eq!(e["release"], "nuvira@0.99.9");
        assert_eq!(e["timestamp"], 1_796_379_330);
        assert_eq!(e["tags"]["component"], "viewer");
        assert_eq!(e["tags"]["installation"], "0123abcd");
        assert_eq!(e["contexts"]["os"]["name"], "Windows");
        assert_eq!(e["contexts"]["os"]["version"], "10.0.26300");
        assert_eq!(e["contexts"]["device"]["arch"], "x86_64");
        let frames = e["exception"]["values"][0]["stacktrace"]["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 3);
        // Outermost first.
        assert_eq!(frames[0]["function"], "main");
        assert_eq!(frames[1]["function"], "nuvira_viewer::cpu::convert");
        assert_eq!(frames[1]["in_app"], true);
        assert_eq!(frames[1]["lineno"], 173);
        assert_eq!(frames[1]["colno"], 30);
        assert_eq!(frames[1]["filename"], r"C:\Users\<user>\nuvira\client\viewer\src\cpu.rs");
        assert_eq!(frames[2]["in_app"], false);
        let text = e.to_string();
        for gone in ["mario", "builder", "x.txt", "4242", "example.com", "ip_address", "\"user\""] {
            assert!(!text.contains(gone), "{gone} in {text}");
        }
        assert!(e.get("user").is_none());
        let e = event(&report, "");
        assert!(e["tags"].get("installation").is_none());
    }

    #[test]
    fn os_split() {
        assert_eq!(split_os("macOS 26.1 aarch64"), ("macOS".into(), "26.1".into(), "aarch64".into()));
        assert_eq!(
            split_os("Ubuntu 24.04.3 LTS x86_64"),
            ("Ubuntu".into(), "24.04.3 LTS".into(), "x86_64".into())
        );
        assert_eq!(split_os("Linux"), ("Linux".into(), String::new(), String::new()));
    }

    /// The whole path to a local collector: the request, its headers and the
    /// event as sent.
    #[tokio::test]
    async fn posted_to_a_collector() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).await.unwrap();
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: "))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    if body.len() >= len {
                        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").await.unwrap();
                        return (head.to_string(), body.to_string());
                    }
                }
            }
        });
        let dsn = Dsn::parse(&format!("http://k3y@127.0.0.1:{port}/1")).unwrap();
        let report = Report::parse(&crate::report::tests::sample()).unwrap().filtered(&Scrub::here());
        send(&dsn, &report, "abcd").await.unwrap();
        let (head, body) = server.await.unwrap();
        assert!(head.starts_with("POST /api/1/store/ HTTP/1.1"), "{head}");
        assert!(head.contains("X-Sentry-Auth: Sentry sentry_version=7, sentry_client=nuvira/"), "{head}");
        assert!(head.contains("sentry_key=k3y"), "{head}");
        let event: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(event["tags"]["installation"], "abcd");
    }
}
