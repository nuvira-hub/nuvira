//! Recent errors: error-level entries of the system log in the last 24 hours
//! (counted, the top sources) and the automatic services that are not
//! running, both through `nuvira_systools` (S2).

use nuvira_proto::v1::{ErrorSource, LogEntries, LogEntry, LogQuery, RecentErrors, ServiceInfo};
use std::collections::HashMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Most sources sent.
const TOP_SOURCES: usize = 5;
/// Most failed services sent.
const MAX_FAILED: usize = 20;
/// Longest last message of a source, in characters.
const MESSAGE_CHARS: usize = 300;
/// Most entries read per log (the most `LogQuery` allows). A log with more
/// errors than this is counted as `LIMIT` and the count marked as a lower
/// bound (`errors_capped`, "1000+"): counting them all would mean reading
/// every entry of a noisy log (a Mac logged 2.27 million errors in 2.3 hours).
const LIMIT: u32 = 1000;

/// The logs counted: Windows System and Application, elsewhere the default one.
#[cfg(windows)]
const SOURCES: &[&str] = &["System", "Application"];
#[cfg(not(windows))]
const SOURCES: &[&str] = &[""];

pub fn recent_errors() -> RecentErrors {
    read(86400)
}

/// The errors of the last `seconds`.
fn read(seconds: i64) -> RecentErrors {
    let started = Instant::now();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let mut entries = Vec::new();
    let mut error = String::new();
    let mut errors_capped = false;
    for source in SOURCES {
        let query = LogQuery {
            source: source.to_string(),
            level: 1,
            since: now - seconds,
            limit: LIMIT,
            ..Default::default()
        };
        match nuvira_systools::logs(&query) {
            Ok(list) => {
                errors_capped |= capped(&list);
                entries.extend(list.entries);
            }
            Err(e) => {
                tracing::debug!(source, error = %e, "diagnostics: log not read");
                error = e.0;
            }
        }
    }
    let logs_ms = started.elapsed().as_millis() as u64;
    // One log read is enough to count: the error is only for none at all.
    if !entries.is_empty() {
        error.clear();
    }
    let (errors_24h, top_sources) = aggregate(&entries);
    let failed_services = match nuvira_systools::services() {
        Ok(list) => failed(&list.services),
        Err(e) => {
            tracing::debug!(error = %e, "diagnostics: services not listed");
            Vec::new()
        }
    };
    tracing::debug!(
        errors = errors_24h,
        capped = errors_capped,
        logs_ms,
        failed = failed_services.len(),
        ms = started.elapsed().as_millis() as u64,
        "diagnostics: recent errors read"
    );
    RecentErrors { errors_24h, top_sources, failed_services, error, errors_capped }
}

/// Whether a log had more errors than were read: `nuvira_systools::logs`
/// says so with `truncated` (more entries matched than `limit`, or the read
/// stopped at its time limit). A log with exactly `LIMIT` errors is not
/// truncated: its count is exact.
pub(crate) fn capped(list: &LogEntries) -> bool {
    list.truncated
}

/// The count of error entries and the sources with most of them (each with
/// its newest message).
pub(crate) fn aggregate(entries: &[LogEntry]) -> (u32, Vec<ErrorSource>) {
    let mut by_source: HashMap<&str, (u32, &LogEntry)> = HashMap::new();
    for e in entries.iter().filter(|e| e.level == 1) {
        let slot = by_source.entry(e.source.as_str()).or_insert((0, e));
        slot.0 += 1;
        if e.time_ms > slot.1.time_ms {
            slot.1 = e;
        }
    }
    let count = by_source.values().map(|(n, _)| *n).sum();
    let mut top: Vec<ErrorSource> = by_source
        .into_iter()
        .map(|(source, (count, last))| ErrorSource {
            source: if source.is_empty() { "?".into() } else { source.to_string() },
            count,
            last_message: one_line(&last.message, MESSAGE_CHARS),
            last_time: last.time_ms.div_euclid(1000),
        })
        .collect();
    top.sort_by(|a, b| {
        b.count.cmp(&a.count).then(b.last_time.cmp(&a.last_time)).then_with(|| a.source.cmp(&b.source))
    });
    top.truncate(TOP_SOURCES);
    (count, top)
}

/// A message on one line, at most `max` characters.
fn one_line(s: &str, max: usize) -> String {
    let words: Vec<&str> = s.split_whitespace().collect();
    let line = words.join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut short: String = line.chars().take(max - 1).collect();
    short.push('…');
    short
}

/// Automatic Windows services that stop with an error code by design:
/// MapsBroker (Downloaded Maps Manager, delayed) exits with 50
/// (ERROR_NOT_SUPPORTED) when it has nothing to do, on every Windows.
const STOP_WITH_ERROR_BY_DESIGN: &[&str] = &["MapsBroker"];

/// Services that should run and failed: on Windows the automatic ones that
/// stopped with an error (an automatic service stopped with exit code 0 is
/// a trigger-start or a run-and-exit one, stopped by design: systools reports
/// those "stopped"); on Linux every failed unit (a failed unit is an error
/// whatever its start); on macOS launchd has no automatic start to compare
/// with (many agents exit with a code by design): none.
pub(crate) fn failed(services: &[ServiceInfo]) -> Vec<String> {
    let mut names: Vec<String> = services
        .iter()
        .filter(|s| s.state == "failed")
        .filter(|s| cfg!(target_os = "linux") || matches!(s.start.as_str(), "auto" | "delayed"))
        .filter(|s| {
            !(cfg!(windows) && STOP_WITH_ERROR_BY_DESIGN.iter().any(|n| n.eq_ignore_ascii_case(&s.name)))
        })
        .map(|s| if s.display_name.is_empty() { s.name.clone() } else { s.display_name.clone() })
        .collect();
    names.sort();
    names.dedup();
    names.truncate(MAX_FAILED);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(source: &str, time: i64, message: &str) -> LogEntry {
        LogEntry {
            time_ms: time * 1000,
            level: 1,
            source: source.into(),
            event_id: 0,
            message: message.into(),
        }
    }

    #[test]
    fn counts_and_ranks_sources() {
        let mut entries = vec![
            entry("disk", 100, "old"),
            entry("disk", 300, "newest\n  of disk"),
            entry("disk", 200, "middle"),
            entry("dns", 400, "x"),
            entry("dns", 50, "y"),
            entry("a", 10, "1"),
            entry("b", 11, "2"),
            entry("c", 12, "3"),
            entry("d", 13, "4"),
            entry("", 14, "5"),
        ];
        entries.push(LogEntry { level: 2, ..entry("disk", 999, "a warning") });
        let (count, top) = aggregate(&entries);
        assert_eq!(count, 10);
        assert_eq!(top.len(), 5);
        assert_eq!((top[0].source.as_str(), top[0].count), ("disk", 3));
        assert_eq!(top[0].last_message, "newest of disk");
        assert_eq!(top[0].last_time, 300);
        assert_eq!((top[1].source.as_str(), top[1].count, top[1].last_time), ("dns", 2, 400));
        // Ties: the most recent first.
        assert_eq!(top[2].source, "?");
        assert_eq!(top[3].source, "d");
        assert_eq!(aggregate(&[]), (0, vec![]));
    }

    #[test]
    fn a_full_log_is_a_lower_bound() {
        let full: Vec<LogEntry> = (0..LIMIT as i64).map(|i| entry("noisy", i, "x")).collect();
        let exact = LogEntries { entries: full.clone(), truncated: false, ..Default::default() };
        let more = LogEntries { entries: full, truncated: true, ..Default::default() };
        // Exactly LIMIT errors: the count is exact.
        assert!(!capped(&exact));
        // More matched than were read: LIMIT is a lower bound.
        assert!(capped(&more));
        assert_eq!(aggregate(&more.entries).0, LIMIT);
        assert!(!capped(&LogEntries::default()));
    }

    #[test]
    fn long_messages_are_cut() {
        let long = "é".repeat(400);
        let (_, top) = aggregate(&[entry("x", 1, &long)]);
        assert_eq!(top[0].last_message.chars().count(), MESSAGE_CHARS);
        assert!(top[0].last_message.ends_with('…'));
        assert_eq!(one_line("short", 300), "short");
    }

    #[test]
    fn failed_services() {
        let s = |name: &str, display: &str, state: &str, start: &str| ServiceInfo {
            name: name.into(),
            display_name: display.into(),
            state: state.into(),
            start: start.into(),
            ..Default::default()
        };
        let list = vec![
            s("a", "Alpha", "failed", "auto"),
            s("b", "", "failed", "delayed"),
            s("c", "Stopped by design", "stopped", "auto"),
            s("d", "Manual broken", "failed", "manual"),
            s("e", "Running", "running", "auto"),
            s("MapsBroker", "Downloaded Maps Manager", "failed", "delayed"),
        ];
        let got = failed(&list);
        if cfg!(target_os = "linux") {
            assert_eq!(got, ["Alpha", "Downloaded Maps Manager", "Manual broken", "b"]);
        } else if cfg!(windows) {
            assert_eq!(got, ["Alpha", "b"]);
        } else {
            assert_eq!(got, ["Alpha", "Downloaded Maps Manager", "b"]);
        }
        let many: Vec<_> = (0..30).map(|i| s(&format!("s{i:02}"), "", "failed", "auto")).collect();
        assert_eq!(failed(&many).len(), MAX_FAILED);
    }

    /// Reads only: the real logs and services of this computer.
    #[test]
    fn reads_this_computer() {
        let r = recent_errors();
        assert!(r.top_sources.len() <= TOP_SOURCES);
        assert!(r.failed_services.len() <= MAX_FAILED);
        assert!(r.top_sources.iter().map(|s| s.count).sum::<u32>() <= r.errors_24h);
        assert!(r.errors_24h <= LIMIT * SOURCES.len() as u32);
        eprintln!(
            "errors_24h {} capped {} sources {} failed services {} error {:?}",
            r.errors_24h,
            r.errors_capped,
            r.top_sources.len(),
            r.failed_services.len(),
            r.error
        );
        // A longer time, to see the counting of real entries (printed: compare
        // with the system's own viewer).
        let month = read(30 * 86400);
        assert!(month.errors_24h >= r.errors_24h);
        eprintln!(
            "30 days: errors {} top {:?}",
            month.errors_24h,
            month.top_sources.iter().map(|s| (s.count, s.last_message.chars().count())).collect::<Vec<_>>()
        );
    }
}
