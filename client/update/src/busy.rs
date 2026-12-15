//! Whether an agent's `busy` flag (a session in progress) still holds, the same on
//! Linux and macOS: only how a process is looked up differs (`/proc` on Linux,
//! `proc_pidinfo` on macOS, see `unix::busy_holds`). Kept out of the `unix` module
//! so that its rules are tested on every platform.

#![cfg_attr(not(unix), allow(dead_code))]

use std::time::Duration;

/// How long a `busy` file without a mark (written by an agent older than
/// `unix::busy_mark`: empty) holds the updates back after it was written: its
/// process cannot be checked.
pub const UNMARKED_BUSY_HOLDS: Duration = Duration::from_secs(12 * 3600);

/// A running process, as far as the `busy` flag needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Process {
    /// Its user.
    pub uid: u32,
    /// Its name (Linux `comm`, macOS `pbi_comm`).
    pub name: String,
    /// Its start time in the unit of the mark (Linux: clock ticks after boot;
    /// macOS: seconds since 1970), when known.
    pub start: Option<u64>,
}

/// Whether a `busy` file with `text`, owned by `uid` and written `age` ago, still
/// means a session in progress: the process of its mark ("<pid>" or "<pid> <start
/// time>") still runs (`process` finds it), as `uid`, is a NuviraHub program and
/// started when the mark says (not another process that got the same id later). A
/// flag without a mark (an older agent) holds for [`UNMARKED_BUSY_HOLDS`]; an
/// unreadable mark does not hold.
pub(crate) fn holds(text: &str, uid: u32, age: Duration, process: impl Fn(u32) -> Option<Process>) -> bool {
    let mut fields = text.split_whitespace();
    let Some(pid) = fields.next() else { return age < UNMARKED_BUSY_HOLDS };
    let Ok(pid) = pid.parse::<u32>() else { return false };
    let start = match fields.next().map(str::parse::<u64>) {
        Some(Ok(start)) => Some(start),
        Some(Err(_)) => return false,
        None => None,
    };
    let Some(found) = process(pid) else { return false };
    found.uid == uid
        && found.name.trim_end().starts_with("nuvira")
        && start.is_none_or(|start| found.start == Some(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRESH: Duration = Duration::from_secs(60);

    fn agent(pid: u32) -> Option<Process> {
        (pid == 4242).then(|| Process { uid: 501, name: "nuvira".into(), start: Some(1_765_000_000) })
    }

    #[test]
    fn a_marked_flag_holds_only_while_its_agent_runs() {
        assert!(holds("4242 1765000000\n", 501, FRESH, agent), "the agent runs");
        assert!(holds("4242\n", 501, FRESH, agent), "no start time in the mark");
        // Old or not, a marked flag holds as long as its agent runs.
        assert!(holds("4242 1765000000", 501, Duration::from_secs(30 * 24 * 3600), agent));
        assert!(!holds("4242 1765000001", 501, FRESH, agent), "the id taken by a process started later");
        assert!(!holds("4242 1765000000", 502, FRESH, agent), "another user's process");
        assert!(!holds("4343 1765000000", 501, FRESH, agent), "the agent is gone");
        let bash = |_| Some(Process { uid: 501, name: "bash".into(), start: Some(1_765_000_000) });
        assert!(!holds("4242 1765000000", 501, FRESH, bash), "not a NuviraHub program");
        let unknown_start = |_| Some(Process { uid: 501, name: "nuvira".into(), start: None });
        assert!(!holds("4242 1765000000", 501, FRESH, unknown_start), "start time not readable");
        assert!(!holds("x y", 501, FRESH, agent), "not a mark");
        assert!(!holds("4242 y", 501, FRESH, agent), "not a mark");
    }

    #[test]
    fn an_empty_flag_of_an_older_agent_holds_for_some_hours() {
        assert!(holds("", 501, FRESH, agent));
        assert!(holds(" \n", 501, UNMARKED_BUSY_HOLDS - Duration::from_secs(1), agent));
        assert!(!holds("", 501, UNMARKED_BUSY_HOLDS, agent));
        assert!(!holds("", 501, Duration::from_secs(16 * 24 * 3600), agent), "a flag of 2026-11-28");
    }
}
