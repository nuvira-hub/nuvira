//! The journal through `journalctl -o json -r`, read as it comes and stopped
//! as soon as enough entries matched (the text filter is applied here, case
//! insensitive: `--grep` needs a journalctl built with PCRE2).
//!
//! Sources: "system" (`--system`: needs the groups systemd-journal / adm /
//! wheel when not root; without them `@system.denied`) and "user" (`--user`,
//! the agent's account's own journal). "" is "system", or "user" when the
//! system journal is not readable.

use super::parse;
use crate::Error;
use crate::common::{self, Query};
use nuvira_proto::v1::{LogEntries, LogQuery};
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

const SOURCES: [&str; 2] = ["system", "user"];

pub fn query(query: &LogQuery) -> Result<LogEntries, Error> {
    let q = Query::new(query, common::now());
    match query.source.as_str() {
        "" => match read("system", &q) {
            Err(e) if e == common::denied() => read("user", &q),
            r => r,
        },
        s @ ("system" | "user") => read(s, &q),
        _ => Err(common::not_found()),
    }
}

fn read(source: &str, q: &Query) -> Result<LogEntries, Error> {
    let since = format!("@{}", q.since);
    let mut args =
        vec![if source == "user" { "--user" } else { "--system" }, "-o", "json", "--no-pager", "-r"];
    args.extend(["--since", &since]);
    match q.level {
        1 => args.extend(["-p", "3"]),
        2 => args.extend(["-p", "4"]),
        _ => {}
    }
    let mut child = Command::new("journalctl")
        .args(&args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { common::unsupported() } else { common::failed(e) }
        })?;
    let mut stderr = child.stderr.take().expect("piped");
    let stderr = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let mut entries = Vec::new();
    let mut truncated = false;
    for line in BufReader::new(child.stdout.take().expect("piped")).split(b'\n') {
        let Ok(line) = line else { break };
        let Some(entry) = parse::journal_entry(&String::from_utf8_lossy(&line)) else { continue };
        if !q.wants_text(&entry) {
            continue;
        }
        if entries.len() == q.limit {
            truncated = true;
            break;
        }
        entries.push(entry);
    }
    // Enough read (or all): journalctl is not needed any more.
    let _ = child.kill();
    let _ = child.wait();
    let stderr = stderr.join().unwrap_or_default();
    if entries.is_empty() {
        let s = stderr.to_ascii_lowercase();
        if s.contains("insufficient permissions") || s.contains("permission denied") {
            return Err(common::denied());
        }
    }
    tracing::debug!(source, count = entries.len(), truncated, "system tools: journal read");
    Ok(LogEntries { entries, sources: SOURCES.iter().map(|s| s.to_string()).collect(), truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads only: the journal of the last day, newest first, filters applied.
    #[test]
    fn reads_the_journal() {
        let now = common::now();
        let day = now - 86400;
        let r = query(&LogQuery { since: day, limit: 30, ..Default::default() }).unwrap();
        // A system whose journal holds no file (the CI's bare ubuntu:22.04 container:
        // the directory exists, journald does not run) has nothing to read.
        fn journal_files(dir: &std::path::Path) -> bool {
            std::fs::read_dir(dir).is_ok_and(|d| {
                d.flatten().any(|e| {
                    let p = e.path();
                    if p.is_dir() { journal_files(&p) } else { p.extension().is_some_and(|x| x == "journal") }
                })
            })
        }
        let has_journal =
            ["/var/log/journal", "/run/log/journal"].iter().any(|d| journal_files(std::path::Path::new(d)));
        if !has_journal && r.entries.is_empty() {
            return;
        }
        assert!(!r.entries.is_empty() && r.entries.len() <= 30);
        assert_eq!(r.sources, SOURCES);
        assert!(r.entries.windows(2).all(|w| w[0].time_ms >= w[1].time_ms), "newest first");
        assert!(r.entries.iter().all(|e| e.time_ms >= day * 1000 - 1000));
        let warn =
            query(&LogQuery { since: now - 7 * 86400, level: 2, limit: 50, ..Default::default() }).unwrap();
        assert!(warn.entries.iter().all(|e| e.level <= 2));
        let word = r.entries.iter().find(|e| !e.source.is_empty()).unwrap().source.to_uppercase();
        let found =
            query(&LogQuery { since: day, text: word.clone(), limit: 5, ..Default::default() }).unwrap();
        assert!(!found.entries.is_empty(), "{word}");
        let user = query(&LogQuery { source: "user".into(), since: now - 7 * 86400, ..Default::default() });
        assert!(user.is_ok(), "{user:?}");
        assert_eq!(
            query(&LogQuery { source: "nope".into(), ..Default::default() }),
            Err(common::not_found())
        );
    }
}
