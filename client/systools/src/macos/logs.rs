//! The unified log through `log show --style ndjson --last <minutes>m
//! --predicate …` (log(1)). It prints oldest first and cannot be reversed: the
//! newest `limit` entries are kept as it reads, and reading stops after
//! `MAX_TIME` (then `truncated`). Default-level messages and above (no
//! `--info` / `--debug`): Info and Debug would be far too many.
//!
//! `log show` reads the whole span asked before the newest entry comes out,
//! so on a noisy Mac (millions of errors a day) the last 24 hours cost a minute
//! of CPU for the newest 1000. The span is therefore read in growing windows
//! (`WINDOWS`, then the whole span): as soon as a window holds more than
//! `limit` entries, its newest `limit` are those of the whole span and reading
//! stops there. A quiet Mac reads the short windows for nothing (cheap: they
//! hold few entries), then the whole span as before: the result is the same.
//!
//! Tried on a Mac on 2026-12-02 (`log show` and export); the reading by
//! windows (b4c6188, same day) NOT TRIED on a Mac yet.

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

/// The windows read before the whole span, in minutes (each about 12 times
/// the one before: a window holding too few entries costs little next to the
/// next one).
const WINDOWS: [i64; 3] = [1, 15, 180];

pub fn query(query: &LogQuery) -> Result<LogEntries, Error> {
    if !matches!(query.source.as_str(), "" | "system") {
        return Err(common::not_found());
    }
    let now = common::now();
    let q = Query::new(query, now);
    let span = ((now - q.since + 59) / 60).max(1);
    let predicate = parse::predicate(q.level, &q.text);
    let deadline = Instant::now() + MAX_TIME;
    let windows = windows(span);
    for (i, &minutes) in windows.iter().enumerate() {
        let read = read_window(minutes, &predicate, q.limit, deadline)?;
        // More than `limit` in this window (its newest are the span's newest),
        // the time is up, or the whole span read.
        if read.overflow || read.timed_out || i + 1 == windows.len() {
            let entries: Vec<_> = read.kept.into_iter().rev().collect();
            let truncated = read.overflow || read.timed_out;
            tracing::debug!(count = entries.len(), truncated, minutes, "system tools: unified log read");
            let sources = SOURCES.iter().map(|s| s.to_string()).collect();
            return Ok(LogEntries { entries, sources, truncated });
        }
    }
    unreachable!("the last window always returns")
}

/// The windows to read for a span of `span` minutes: those of `WINDOWS`
/// shorter than it, then the span itself.
fn windows(span: i64) -> Vec<i64> {
    let mut list: Vec<i64> = WINDOWS.iter().copied().filter(|&m| m < span).collect();
    list.push(span);
    list
}

struct Window {
    /// The newest `limit` entries read, oldest first.
    kept: VecDeque<nuvira_proto::v1::LogEntry>,
    /// More than `limit` entries matched.
    overflow: bool,
    /// Stopped at the deadline.
    timed_out: bool,
}

/// One `log show` of the last `minutes`.
fn read_window(minutes: i64, predicate: &str, limit: usize, deadline: Instant) -> Result<Window, Error> {
    let last = format!("{minutes}m");
    let mut child = Command::new("/usr/bin/log")
        .args(["show", "--style", "ndjson", "--last", &last, "--predicate", predicate])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(common::failed)?;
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
    let mut kept: VecDeque<nuvira_proto::v1::LogEntry> = VecDeque::with_capacity(limit);
    let mut overflow = false;
    let mut timed_out = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => {
                let Some(e) = parse::log_entry(&String::from_utf8_lossy(&line)) else { continue };
                if kept.len() == limit {
                    kept.pop_front();
                    overflow = true;
                }
                kept.push_back(e);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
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
    Ok(Window { kept, overflow, timed_out })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_grow_up_to_the_span() {
        assert_eq!(windows(1), [1]);
        assert_eq!(windows(2), [1, 2]);
        assert_eq!(windows(60), [1, 15, 60]);
        assert_eq!(windows(180), [1, 15, 180]);
        assert_eq!(windows(1440), [1, 15, 180, 1440]);
    }
}
