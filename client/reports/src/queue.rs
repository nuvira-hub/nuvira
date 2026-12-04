//! Which crash files went where: empty markers in `crashes/sent`
//! (`<file>.server`, `<file>.project`), a wait before the next attempt after a
//! failure (`<file>.<leg>.retry`: attempts and Unix time of the next one), and a
//! claim (`<file>.<leg>.lock`) so that two programs sharing the folder (the app
//! and a person's service agent on Linux) do not send the same file together.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where a report goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leg {
    /// The device's own server (its administrator).
    Server,
    /// The NuviraHub developers' collector.
    Project,
}

impl Leg {
    fn suffix(self) -> &'static str {
        match self {
            Leg::Server => "server",
            Leg::Project => "project",
        }
    }
}

/// The folder of the markers.
pub const SENT: &str = "sent";
/// Longest wait between two attempts.
pub const MAX_WAIT: Duration = Duration::from_secs(24 * 3600);
/// A claim older than this is a program that died while sending.
const CLAIM_LIFE: Duration = Duration::from_secs(5 * 60);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn marker(dir: &Path, name: &str, leg: Leg, extra: &str) -> PathBuf {
    dir.join(SENT).join(format!("{name}.{}{extra}", leg.suffix()))
}

/// The crash files of `dir`, oldest first.
pub fn crash_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("crash-") && n.ends_with(".txt"))
        })
        .collect();
    files.sort();
    files
}

pub fn is_sent(dir: &Path, name: &str, leg: Leg) -> bool {
    marker(dir, name, leg, "").exists()
}

/// The crash files not yet sent on `leg` whose wait after a failure is over.
pub fn due(dir: &Path, leg: Leg) -> Vec<PathBuf> {
    clean(dir);
    let now = now();
    crash_files(dir)
        .into_iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            !is_sent(dir, name, leg) && retry_state(dir, name, leg).is_none_or(|(_, next)| next <= now)
        })
        .collect()
}

pub fn mark_sent(dir: &Path, name: &str, leg: Leg) {
    let _ = std::fs::create_dir_all(dir.join(SENT));
    let _ = std::fs::write(marker(dir, name, leg, ""), b"");
    let _ = std::fs::remove_file(marker(dir, name, leg, ".retry"));
}

fn retry_state(dir: &Path, name: &str, leg: Leg) -> Option<(u32, u64)> {
    let text = std::fs::read_to_string(marker(dir, name, leg, ".retry")).ok()?;
    let mut parts = text.split_whitespace().map(|p| p.parse::<u64>().ok());
    Some((parts.next()??.min(u32::MAX as u64) as u32, parts.next()??))
}

/// The wait after `attempts` failures: 1, 2, 4… minutes, at most [`MAX_WAIT`].
pub fn wait_after(attempts: u32) -> Duration {
    Duration::from_secs(60u64.saturating_mul(1u64 << attempts.saturating_sub(1).min(20))).min(MAX_WAIT)
}

/// An attempt failed: the next one waits longer. Returns the wait.
pub fn failed(dir: &Path, name: &str, leg: Leg) -> Duration {
    let attempts = retry_state(dir, name, leg).map_or(0, |(n, _)| n) + 1;
    let wait = wait_after(attempts);
    let _ = std::fs::create_dir_all(dir.join(SENT));
    let _ =
        std::fs::write(marker(dir, name, leg, ".retry"), format!("{attempts} {}", now() + wait.as_secs()));
    wait
}

/// This program sends `name` on `leg` while it holds the claim.
pub struct Claim(PathBuf);

impl Claim {
    pub fn take(dir: &Path, name: &str, leg: Leg) -> Option<Claim> {
        let _ = std::fs::create_dir_all(dir.join(SENT));
        let path = marker(dir, name, leg, ".lock");
        let stale = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().unwrap_or_default() > CLAIM_LIFE);
        if stale {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::OpenOptions::new().write(true).create_new(true).open(&path).ok()?;
        // Sent by the other program meanwhile.
        if is_sent(dir, name, leg) {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(Claim(path))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Keeps the last [`nuvira_crashlog::KEEP`] crash files and removes the markers
/// of the files that are gone.
pub fn clean(dir: &Path) {
    nuvira_crashlog::rotate(dir, nuvira_crashlog::KEEP);
    let Ok(entries) = std::fs::read_dir(dir.join(SENT)) else { return };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let crash = name.split(".txt.").next().map(|n| format!("{n}.txt")).unwrap_or_default();
        if !dir.join(&crash).is_file() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// "Delete unsent reports": the crash files not sent anywhere yet. Returns how many.
pub fn delete_unsent(dir: &Path) -> usize {
    let mut deleted = 0;
    for path in crash_files(dir) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        if !is_sent(dir, &name, Leg::Server)
            && !is_sent(dir, &name, Leg::Project)
            && std::fs::remove_file(&path).is_ok()
        {
            deleted += 1;
        }
    }
    clean(dir);
    deleted
}

/// How many crash files are not sent anywhere yet.
pub fn unsent_count(dir: &Path) -> usize {
    crash_files(dir)
        .iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            !is_sent(dir, name, Leg::Server) && !is_sent(dir, name, Leg::Project)
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nuvira-queue-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sent_files_are_not_due_again() {
        let dir = folder("sent");
        std::fs::write(dir.join("crash-20261204-101530-000-app-1.txt"), "a").unwrap();
        std::fs::write(dir.join("crash-20261204-101531-000-viewer-2.txt"), "b").unwrap();
        std::fs::write(dir.join("notes.txt"), "not a crash").unwrap();
        assert_eq!(due(&dir, Leg::Server).len(), 2);
        mark_sent(&dir, "crash-20261204-101530-000-app-1.txt", Leg::Server);
        let left = due(&dir, Leg::Server);
        assert_eq!(left.len(), 1);
        assert!(left[0].ends_with("crash-20261204-101531-000-viewer-2.txt"));
        // The other leg is independent.
        assert_eq!(due(&dir, Leg::Project).len(), 2);
        assert_eq!(unsent_count(&dir), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failure_waits_longer_each_time() {
        assert_eq!(wait_after(1), Duration::from_secs(60));
        assert_eq!(wait_after(2), Duration::from_secs(120));
        assert_eq!(wait_after(5), Duration::from_secs(960));
        assert_eq!(wait_after(30), MAX_WAIT);
        let dir = folder("retry");
        let name = "crash-20261204-101530-000-app-1.txt";
        std::fs::write(dir.join(name), "a").unwrap();
        assert_eq!(failed(&dir, name, Leg::Project), Duration::from_secs(60));
        assert!(due(&dir, Leg::Project).is_empty());
        assert_eq!(due(&dir, Leg::Server).len(), 1);
        assert_eq!(failed(&dir, name, Leg::Project), Duration::from_secs(120));
        // Its time came: due again; once sent, the wait is gone.
        std::fs::write(marker(&dir, name, Leg::Project, ".retry"), "2 0").unwrap();
        assert_eq!(due(&dir, Leg::Project).len(), 1);
        mark_sent(&dir, name, Leg::Project);
        assert!(!marker(&dir, name, Leg::Project, ".retry").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_sender_at_a_time() {
        let dir = folder("claim");
        let name = "crash-20261204-101530-000-app-1.txt";
        std::fs::write(dir.join(name), "a").unwrap();
        let first = Claim::take(&dir, name, Leg::Project).unwrap();
        assert!(Claim::take(&dir, name, Leg::Project).is_none());
        assert!(Claim::take(&dir, name, Leg::Server).is_some());
        drop(first);
        mark_sent(&dir, name, Leg::Project);
        assert!(Claim::take(&dir, name, Leg::Project).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleting_and_keeping_twenty() {
        let dir = folder("delete");
        for i in 0..25 {
            std::fs::write(dir.join(format!("crash-20261204-1015{i:02}-000-app-1.txt")), "a").unwrap();
        }
        mark_sent(&dir, "crash-20261204-101524-000-app-1.txt", Leg::Server);
        // A marker of a file already rotated away.
        mark_sent(&dir, "crash-20261204-101500-000-app-1.txt", Leg::Server);
        clean(&dir);
        assert_eq!(crash_files(&dir).len(), nuvira_crashlog::KEEP);
        assert!(!marker(&dir, "crash-20261204-101500-000-app-1.txt", Leg::Server, "").exists());
        assert_eq!(delete_unsent(&dir), nuvira_crashlog::KEEP - 1);
        let left = crash_files(&dir);
        assert_eq!(left.len(), 1);
        assert!(left[0].ends_with("crash-20261204-101524-000-app-1.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
