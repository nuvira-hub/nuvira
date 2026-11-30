//! The unified log through `log show --style ndjson --last <minutes>m
//! --predicate …` (log(1)). It prints oldest first and cannot be reversed: the
//! newest `limit` entries are kept as it reads, and reading stops after
//! `MAX_TIME` (then `truncated`). Default-level messages and above (no
//! `--info` / `--debug`): Info and Debug would be far too many.
//!
//! NOT TRIED on a Mac yet.

use super::parse;
use crate::Error;
use crate::common::{self, Query};
use nuvira_proto::v1::{LogEntries, LogQuery};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const SOURCES: [&str; 1] = ["system"];
const MAX_TIME: Duration = Duration::from_secs(90);

pub fn query(query: &LogQuery) -> Result<LogEntries, Error> {
    if !matches!(query.source.as_str(), "" | "system") {
        return Err(common::not_found());
    }
    let now = common::now();
    let q = Query::new(query, now);
    let minutes = format!("{}m", ((now - q.since + 59) / 60).max(1));
    let predicate = parse::predicate(q.level, &q.text);
    let mut child = Command::new("/usr/bin/log")
        .args(["show", "--style", "ndjson", "--last", &minutes, "--predicate", &predicate])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| common::failed(e))?;
    let mut stderr = child.stderr.take().expect("piped");
    let stderr = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    // Lines come through a channel so that the time limit holds while `log` is silent.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(1024);
    let stdout = child.stdout.take().expect("piped");
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + MAX_TIME;
    let mut kept: VecDeque<nuvira_proto::v1::LogEntry> = VecDeque::with_capacity(q.limit);
    let mut truncated = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => {
                let Some(e) = parse::log_entry(&String::from_utf8_lossy(&line)) else { continue };
                if kept.len() == q.limit {
                    kept.pop_front();
                    truncated = true;
                }
                kept.push_back(e);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                truncated = true;
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let status = child.wait();
    let stderr = stderr.join().unwrap_or_default();
    if kept.is_empty() && status.is_ok_and(|s| !s.success()) && !stderr.trim().is_empty() {
        return Err(common::failed(common::first_line(&stderr)));
    }
    let entries: Vec<_> = kept.into_iter().rev().collect();
    tracing::debug!(count = entries.len(), truncated, "system tools: unified log read");
    Ok(LogEntries { entries, sources: SOURCES.iter().map(|s| s.to_string()).collect(), truncated })
}
