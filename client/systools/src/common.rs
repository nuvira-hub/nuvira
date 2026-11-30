//! Shared by every system: error keys, log query limits, time conversions.

use crate::Error;
use nuvira_proto::v1::{LogEntry, LogQuery};

pub fn not_found() -> Error {
    Error("@system.not_found".into())
}

pub fn changed() -> Error {
    Error("@system.changed".into())
}

pub fn denied() -> Error {
    Error("@system.denied".into())
}

#[cfg_attr(windows, allow(dead_code))]
pub fn unsupported() -> Error {
    Error("@system.unsupported".into())
}

pub fn failed(detail: impl std::fmt::Display) -> Error {
    Error(format!("@system.failed: {detail}"))
}

/// Our own service (Windows `nuvira`, systemd `nuvira-agent.service`, launchd
/// `io.github.nuvira-hub.nuvira.*`): stopping or restarting it would cut the
/// session, so it is never changed from here.
pub fn is_own_service(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "nuvira"
        || name.starts_with("nuvira-")
        || name.starts_with("nuvira.")
        || name.starts_with("nuvira@")
        || name.starts_with("io.github.nuvira-hub.nuvira")
}

/// The most entries a query may return, and the default.
pub const MAX_ENTRIES: usize = 1000;
pub const DEFAULT_ENTRIES: usize = 500;

/// The limits of a log query, normalised.
pub struct Query {
    pub limit: usize,
    /// Unix seconds.
    pub since: i64,
    /// 0 all, 1 errors, 2 warnings and errors.
    pub level: u32,
    /// Lower case; empty: no filter.
    pub text: String,
}

impl Query {
    pub fn new(q: &LogQuery, now: i64) -> Self {
        let limit = match q.limit as usize {
            0 => DEFAULT_ENTRIES,
            n => n.min(MAX_ENTRIES),
        };
        let since = if q.since <= 0 { now - 3600 } else { q.since.min(now) };
        Self { limit, since, level: q.level.min(2), text: q.text.trim().to_lowercase() }
    }

    /// Whether the text filter matches (case-insensitive, message or source).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn wants_text(&self, e: &LogEntry) -> bool {
        self.text.is_empty()
            || e.message.to_lowercase().contains(&self.text)
            || e.source.to_lowercase().contains(&self.text)
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// (year, month, day) of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// "YYYY-MM-DDTHH:MM:SS" (UTC) of unix seconds.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn iso_utc(secs: i64) -> String {
    let (y, mo, d) = civil_from_days(secs.div_euclid(86400));
    let s = secs.rem_euclid(86400);
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Unix milliseconds of "YYYY-MM-DD HH:MM:SS[.ffffff][+-HHMM]" (also with "T"
/// between date and time and "Z"); `None` when it does not parse.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_timestamp_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, se) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if b[4] != b'-' || b[7] != b'-' || !(b[10] == b' ' || b[10] == b'T') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let mut rest = &s[19..];
    let mut ms = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        let f = &frac[..digits];
        let mut v: i64 = f.get(..3.min(digits))?.parse().unwrap_or(0);
        for _ in digits..3 {
            v *= 10;
        }
        ms = v;
        rest = &frac[digits..];
    }
    let rest = rest.trim();
    let offset = if rest.is_empty() || rest == "Z" {
        0
    } else {
        let sign = match rest.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let r = rest[1..].replace(':', "");
        if r.len() != 4 {
            return None;
        }
        sign * (r[0..2].parse::<i64>().ok()? * 3600 + r[2..4].parse::<i64>().ok()? * 60)
    };
    let secs = days_from_civil(y, mo as u32, d as u32) * 86400 + h * 3600 + mi * 60 + se - offset;
    Some(secs * 1000 + ms)
}

/// Runs a command with a time limit, without a terminal or a pager, in the C
/// locale (its messages are parsed). Returns (success, stdout, stderr).
#[cfg(unix)]
pub fn run(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<(bool, String, String), Error> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("SYSTEMD_PAGER", "")
        .env("PAGER", "cat")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                unsupported()
            } else {
                failed(format!("{program}: {e}"))
            }
        })?;
    // Read both pipes on threads so that neither fills up.
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let err = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err.read_to_end(&mut v);
        v
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(format!("{program}: timed out")));
            }
            Err(e) => return Err(failed(format!("{program}: {e}"))),
        }
    };
    let out = String::from_utf8_lossy(&out.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&err.join().unwrap_or_default()).into_owned();
    Ok((status.success(), out, err))
}

/// The first line of a command's error output, for "@system.failed: …".
#[cfg(unix)]
pub fn first_line(s: &str) -> String {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("error").chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for days in [-1000_i64, -1, 0, 1, 365, 10957, 20000, 21000, 50000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(days_from_civil(2000, 1, 1), 10957);
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00");
        assert_eq!(iso_utc(1_796_072_194), "2026-11-30T20:56:34");
    }

    #[test]
    fn timestamps() {
        assert_eq!(parse_timestamp_ms("1970-01-01 00:00:01.5+0000"), Some(1500));
        assert_eq!(parse_timestamp_ms("1970-01-01 01:00:00.123456+0100"), Some(123));
        assert_eq!(parse_timestamp_ms("1970-01-01T00:00:00-0030"), Some(1_800_000));
        assert_eq!(parse_timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp_ms("2026-11-30 10:15:30.000000+0100"), Some(1_796_030_130_000));
        assert_eq!(parse_timestamp_ms("garbage"), None);
    }

    #[test]
    fn query_limits() {
        let q = Query::new(&LogQuery { limit: 5000, since: 0, level: 9, ..Default::default() }, 10_000);
        assert_eq!((q.limit, q.since, q.level), (MAX_ENTRIES, 6400, 2));
        let q = Query::new(&LogQuery { text: " Disk ".into(), ..Default::default() }, 10_000);
        assert_eq!((q.limit, q.text.as_str()), (DEFAULT_ENTRIES, "disk"));
    }

    #[test]
    fn own_services() {
        for n in ["nuvira", "nuvira-agent.service", "io.github.nuvira-hub.nuvira.agent", "Nuvira"] {
            assert!(is_own_service(n), "{n}");
        }
        for n in ["nuviranot", "sshd.service", "com.apple.nuvira"] {
            assert!(!is_own_service(n), "{n}");
        }
    }
}
