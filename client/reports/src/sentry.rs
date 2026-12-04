//! The copy for the NuviraHub developers: one event per crash to the project's
//! GlitchTip (Sentry-compatible, `store` API), only with its own consent. No
//! Sentry SDK: a JSON event built here from the filtered report, posted with
//! the DSN's public key (made to ship inside programs: it only lets one send
//! events to that project).
//!
//! The programs ship without debug symbols; each release's are uploaded to the
//! same GlitchTip (tools/upload-symbols.sh). The event carries the stack as
//! instruction addresses and the program's image with its debug ID
//! (`debug_meta`), and GlitchTip turns them into functions, files and lines
//! (docs/54-error-reports.md, "Symbols").

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use nuvira_crashlog::native::Trace;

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

/// The stack from its addresses (outermost first, as Sentry wants them) and
/// the `debug_meta` naming the program's image; `None` without the program's
/// image and its debug ID. Only frames in the program's image carry their
/// address: GlitchTip resolves a stack trace with one debug file, so an address
/// in a system library would be looked up in the program's symbols. Those
/// frames carry their library and offset as the function's name instead.
pub fn native_frames(trace: &Trace) -> Option<(Vec<Value>, Value)> {
    let own = trace.images.iter().position(|i| i.own && !i.debug_id.is_empty())?;
    let image = &trace.images[own];
    let mut frames: Vec<Value> = trace
        .frames
        .iter()
        .map(|(addr, index)| match index.and_then(|i| trace.images.get(i).map(|m| (i, m))) {
            // The function's name is GlitchTip's once resolved; until then
            // (the first report of a release, while GlitchTip builds its cache
            // of the symbols) the image and offset.
            Some((i, m)) if i == own => json!({
                "function": format!("{}+0x{:x}", m.name, addr.wrapping_sub(m.base)),
                "instruction_addr": format!("0x{addr:x}"),
                "image_addr": format!("0x{:x}", m.base),
                "package": m.name,
                "in_app": true,
            }),
            Some((_, m)) => json!({
                "function": format!("{}+0x{:x}", m.name, addr.wrapping_sub(m.base)),
                "package": m.name,
                "in_app": false,
            }),
            None => json!({ "function": format!("0x{addr:x}"), "in_app": false }),
        })
        .collect();
    frames.reverse();
    let mut meta = json!({
        "type": image.kind,
        "debug_id": image.debug_id,
        "image_addr": format!("0x{:x}", image.base),
        "image_size": image.size,
        "code_file": image.name,
    });
    if !image.code_id.is_empty() {
        meta["code_id"] = image.code_id.clone().into();
    }
    if !image.debug_file.is_empty() {
        meta["debug_file"] = image.debug_file.clone().into();
    }
    Some((frames, json!({ "images": [meta] })))
}

/// The architecture as Sentry's symbol files name it (`aarch64` is `arm64`).
fn sentry_arch(arch: &str) -> &str {
    match arch {
        "aarch64" => "arm64",
        "i686" | "i586" | "i386" => "x86",
        other => other,
    }
}

/// The event for GlitchTip. No user, no server name, no IP: the installation's
/// random ID only as a tag, for grouping.
pub fn event(report: &Report, installation: &str) -> Value {
    let (os_name, os_version, arch) = split_os(&report.os);
    let mut tags = json!({ "component": report.component, "os.name": os_name, "arch": arch });
    if !installation.is_empty() {
        tags["installation"] = installation.into();
    }
    let mut extra = json!({
        "location": report.location,
        "thread": report.thread,
        "uptime_s": report.uptime_s,
        "log": report.log,
    });
    // With the addresses the frames come from them (the text's names are
    // `<unknown>` without symbols); the text stays, for the system's frames.
    let (stacktrace, debug_meta) = match native_frames(&report.native) {
        Some((frames, meta)) => {
            extra["backtrace"] = report.backtrace.chars().take(16 << 10).collect::<String>().into();
            (json!({ "frames": frames, "instruction_addr_adjustment": "all" }), Some(meta))
        }
        None => (json!({ "frames": frames(&report.backtrace) }), None),
    };
    let mut event = json!({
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
            "device": { "arch": sentry_arch(&arch) },
        },
        "exception": { "values": [{
            "type": "panic",
            "value": report.message.chars().take(2000).collect::<String>(),
            "mechanism": { "type": "panic", "handled": false },
            "stacktrace": stacktrace,
        }]},
        "extra": extra,
    });
    if let Some(meta) = debug_meta {
        event["debug_meta"] = meta;
    }
    event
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

    /// With the addresses: frames for GlitchTip's symbols, the program's image.
    #[test]
    fn the_event_with_addresses() {
        let report = Report::parse(&crate::report::tests::sample_native())
            .unwrap()
            .filtered(&Scrub::with(&["mario".into()], &[]));
        let e = event(&report, "");
        let st = &e["exception"]["values"][0]["stacktrace"];
        assert_eq!(st["instruction_addr_adjustment"], "all");
        let frames = st["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 4);
        // Outermost first: the unknown one, the system's, then the program's.
        assert_eq!(frames[0]["function"], "0x1000");
        assert_eq!(frames[1]["function"], "<user>'s KERNEL32.DLL+0x2dda7");
        assert!(frames[1].get("instruction_addr").is_none());
        assert_eq!(frames[3]["instruction_addr"], "0x7ff6a1b21234");
        assert_eq!(frames[3]["function"], "nuvira.exe+0x1234");
        assert_eq!(frames[3]["image_addr"], "0x7ff6a1b20000");
        assert_eq!(frames[3]["package"], "nuvira.exe");
        assert_eq!(frames[3]["in_app"], true);
        let images = e["debug_meta"]["images"].as_array().unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0]["type"], "pe");
        assert_eq!(images[0]["debug_id"], "3c7f1a2b-4d5e-6f70-8192-a3b4c5d6e7f8-1");
        assert_eq!(images[0]["code_id"], "5f3a0b1c2a5c000");
        assert_eq!(images[0]["debug_file"], "nuvira.pdb");
        assert_eq!(images[0]["code_file"], "nuvira.exe");
        assert_eq!(images[0]["image_addr"], "0x7ff6a1b20000");
        assert_eq!(images[0]["image_size"], 0x2a5_c000);
        assert!(e["extra"]["backtrace"].as_str().unwrap().contains("nuvira_viewer::cpu::convert"));
        // Without the addresses (older crash files): the frames of the text.
        let old = event(&Report::parse(&crate::report::tests::sample()).unwrap(), "");
        assert!(old.get("debug_meta").is_none());
        assert_eq!(old["exception"]["values"][0]["stacktrace"]["frames"].as_array().unwrap().len(), 3);
        assert_eq!(sentry_arch("aarch64"), "arm64");
        assert_eq!(sentry_arch("x86_64"), "x86_64");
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
