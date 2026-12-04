//! A crash file of `nuvira-crashlog` read back, and what of it leaves the
//! computer once filtered ([`Report::filtered`]): component, version, system,
//! time, message, location, backtrace, the last lines of the log. Not the
//! process ID, not the computer's or the user's names.

use std::fmt::Write as _;
use std::path::Path;

use crate::filter::Scrub;

/// Longest text sent to the device's server (its messages are at most 64 KB).
pub const MAX_TEXT: usize = 48 << 10;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// From the file's content: the same at every attempt.
    pub id: String,
    pub component: String,
    pub version: String,
    pub os: String,
    /// Unix seconds (0: unknown).
    pub time: i64,
    pub uptime_s: u64,
    pub thread: String,
    pub message: String,
    pub location: String,
    pub backtrace: String,
    pub log: Vec<String>,
}

impl Report {
    pub fn read(path: &Path) -> Option<Report> {
        Report::parse(&std::fs::read_to_string(path).ok()?)
    }

    /// A crash file's text; `None` if it is not one.
    pub fn parse(text: &str) -> Option<Report> {
        let text = text.replace("\r\n", "\n");
        if !text.starts_with("NuviraHub crash report") {
            return None;
        }
        let (head, rest) = text.split_once("\nbacktrace:\n").unwrap_or((&text, ""));
        let log_title = format!("\n{}\n", nuvira_crashlog::LOG_SECTION);
        let (backtrace, log) = rest.split_once(&log_title).unwrap_or((rest, ""));
        let field = |key: &str| {
            head.lines().find_map(|l| l.strip_prefix(&format!("{key}: ")).map(|v| v.trim().to_string()))
        };
        let component = field("component")?;
        let message = match (head.find("\nmessage: "), head.find("\nlocation: ")) {
            (Some(start), Some(end)) if end > start => head[start + 10..end].trim().to_string(),
            _ => field("message").unwrap_or_default(),
        };
        let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
        Some(Report {
            id: digest.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect(),
            component,
            version: field("version").unwrap_or_default(),
            os: field("os").unwrap_or_default(),
            time: field("time").as_deref().map(parse_time).unwrap_or(0),
            uptime_s: field("uptime").and_then(|u| u.trim_end_matches(" s").trim().parse().ok()).unwrap_or(0),
            thread: field("thread").unwrap_or_default(),
            message,
            location: field("location").unwrap_or_default(),
            backtrace: backtrace.trim_end().to_string(),
            log: log.lines().map(str::to_string).filter(|l| !l.trim().is_empty()).collect(),
        })
    }

    /// What may leave the computer (see [`crate::filter`]).
    pub fn filtered(&self, scrub: &Scrub) -> Report {
        Report {
            id: self.id.clone(),
            component: self.component.clone(),
            version: self.version.clone(),
            os: scrub.text(&self.os),
            time: self.time,
            uptime_s: self.uptime_s,
            thread: scrub.text(&self.thread),
            message: scrub.text(&self.message),
            location: scrub.code(&self.location),
            backtrace: scrub.code(&self.backtrace),
            log: self.log.iter().map(|l| scrub.text(l)).collect(),
        }
    }

    /// The report as text, at most [`MAX_TEXT`] bytes (the backtrace's end and the
    /// log's oldest lines go first).
    pub fn text(&self) -> String {
        let head = |backtrace: &str, log: &[String]| {
            let mut s = String::new();
            let _ = writeln!(s, "NuviraHub crash report");
            let _ = writeln!(s, "component: {}", self.component);
            let _ = writeln!(s, "version: {}", self.version);
            let _ = writeln!(s, "os: {}", self.os);
            let _ = writeln!(s, "uptime: {} s", self.uptime_s);
            let _ = writeln!(s, "thread: {}", self.thread);
            let _ = writeln!(s, "message: {}", self.message);
            let _ = writeln!(s, "location: {}", self.location);
            let _ = writeln!(s, "\nbacktrace:\n{backtrace}");
            if !log.is_empty() {
                let _ = writeln!(s, "\n{}", nuvira_crashlog::LOG_SECTION);
                for line in log {
                    let _ = writeln!(s, "{line}");
                }
            }
            s
        };
        let mut log: &[String] = &self.log;
        let mut backtrace = self.backtrace.clone();
        loop {
            let text = head(&backtrace, log);
            if text.len() <= MAX_TEXT {
                return text;
            }
            if !log.is_empty() {
                log = &log[1..];
            } else {
                let keep = floor_char_boundary(
                    &backtrace,
                    backtrace.len().saturating_sub(text.len() - MAX_TEXT + 32),
                );
                backtrace.truncate(keep);
                backtrace.push_str("\n(cut)");
                if keep == 0 {
                    return head("(cut)", &[]).chars().take(MAX_TEXT / 4).collect();
                }
            }
        }
    }

    /// The message for the device's server.
    pub fn to_proto(&self) -> nuvira_proto::v1::ErrorReport {
        nuvira_proto::v1::ErrorReport {
            id: self.id.clone(),
            component: self.component.clone(),
            version: self.version.clone(),
            os: self.os.clone(),
            time: self.time,
            message: self.message.chars().take(1000).collect(),
            location: self.location.chars().take(300).collect(),
            text: self.text(),
        }
    }
}

fn floor_char_boundary(s: &str, mut at: usize) -> usize {
    at = at.min(s.len());
    while at > 0 && !s.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// `2026-12-04 10:15:30.123 UTC` → Unix seconds (0 if unreadable).
fn parse_time(text: &str) -> i64 {
    let parse = || -> Option<i64> {
        let (date, time) = text.trim().trim_end_matches("UTC").trim().split_once(' ')?;
        let mut d = date.split('-').map(|p| p.parse::<i64>());
        let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
        let mut t = time.split(['.', ':']).map(|p| p.parse::<i64>());
        let (h, mi, s) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
        Some(days_from_civil(y, m, day) * 86_400 + h * 3600 + mi * 60 + s)
    };
    parse().unwrap_or(0)
}

/// Days since 1970-01-01 (H. Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> String {
        "NuviraHub crash report (kept on this computer; sent only when error reports are on)\r\n\
         component: viewer\r\n\
         version: 0.99.9\r\n\
         os: Windows 10.0.26300 x86_64\r\n\
         time: 2026-12-04 10:15:30.123 UTC\r\n\
         uptime: 42 s\r\n\
         pid: 4242\r\n\
         thread: main\r\n\
         message: called `Option::unwrap()` on a `None` value\r\nfor C:\\Users\\mario\\Desktop\\x.txt\r\n\
         location: client/viewer/src/cpu.rs:173:30\r\n\
         \r\n\
         backtrace:\r\n\
         \x20  0: std::backtrace::Backtrace::force_capture\r\n\
         \x20            at /rustc/abc/library/std/src/backtrace.rs:331:13\r\n\
         \x20  1: nuvira_viewer::cpu::convert\r\n\
         \x20            at C:\\Users\\builder\\nuvira\\client\\viewer\\src\\cpu.rs:173:30\r\n\
         \x20  2: main\r\n\
         \r\n\
         log (last lines):\r\n\
         2026-12-04T10:15:29Z  INFO nuvira_viewer: session with 123 456 789 on nuvira.example.com\r\n\
         2026-12-04T10:15:30Z  WARN nuvira_viewer: frame late\r\n"
            .to_string()
    }

    #[test]
    fn a_crash_file_read_back() {
        let r = Report::parse(&sample()).unwrap();
        assert_eq!(r.component, "viewer");
        assert_eq!(r.version, "0.99.9");
        assert_eq!(r.os, "Windows 10.0.26300 x86_64");
        assert_eq!(r.time, 1_796_379_330);
        assert_eq!(r.uptime_s, 42);
        assert_eq!(r.thread, "main");
        assert!(
            r.message.starts_with("called `Option::unwrap()`") && r.message.contains("x.txt"),
            "{}",
            r.message
        );
        assert_eq!(r.location, "client/viewer/src/cpu.rs:173:30");
        assert!(
            r.backtrace.trim_start().starts_with("0: std::backtrace") && r.backtrace.ends_with("2: main"),
            "{}",
            r.backtrace
        );
        assert_eq!(r.log.len(), 2);
        assert_eq!(r.id.len(), 32);
        assert_eq!(Report::parse(&sample()).unwrap().id, r.id);
        assert!(Report::parse("something else").is_none());
    }

    #[test]
    fn filtered_and_sent_as_text() {
        let r = Report::parse(&sample()).unwrap().filtered(&Scrub::with(&["mario".into()], &[]));
        let text = r.to_proto().text;
        for gone in ["mario", "builder", "Desktop", "x.txt", "123 456 789", "example.com", "pid", "4242"] {
            assert!(!text.contains(gone), "{gone} in\n{text}");
        }
        for kept in [
            "component: viewer",
            "version: 0.99.9",
            "location: client/viewer/src/cpu.rs:173:30",
            r"C:\Users\<user>\nuvira\client\viewer\src\cpu.rs:173:30",
            "nuvira_viewer::cpu::convert",
            "WARN nuvira_viewer: frame late",
        ] {
            assert!(text.contains(kept), "{kept} missing in\n{text}");
        }
        let p = r.to_proto();
        assert_eq!((p.component.as_str(), p.time), ("viewer", 1_796_379_330));
    }

    #[test]
    fn long_reports_are_cut() {
        let mut r = Report::parse(&sample()).unwrap();
        r.log = (0..5000).map(|i| format!("log line {i} with some words in it")).collect();
        let text = r.text();
        assert!(text.len() <= MAX_TEXT);
        assert!(text.contains("log line 4999") && !text.contains("log line 0 "));
        r.log.clear();
        r.backtrace = "é frame\n".repeat(20_000);
        let text = r.text();
        assert!(text.len() <= MAX_TEXT && text.contains("(cut)"), "{}", text.len());
    }
}
