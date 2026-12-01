//! Automatic updates of an installed NuviraHub (see `nuvira_update`).
//!
//! The service asks its server for a newer version 2 minutes after starting and
//! then every 6 hours. A version correctly signed with the NuviraHub release key is
//! downloaded into the data folder (writable only by SYSTEM and administrators,
//! so nobody can swap it before it runs) and, once no session is in progress,
//! started as `nuvira.exe service update`: that process stops this service,
//! replaces the installed program and starts the service again, keeping server,
//! ID and passwords. When an installation did not go through, the same version is
//! tried again after 1, 2, 4 and then every 6 hours, also across restarts of the
//! service ([`ATTEMPTS_FILE`]).

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use tracing::{info, warn};

use crate::config::{self, ServiceConfig};

const FIRST_CHECK: Duration = Duration::from_secs(120);
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RETRY: Duration = Duration::from_secs(3600);
/// The downloaded program, in the update folder, whatever its version.
const UPDATE_EXE: &str = "nuvira-update.exe";
/// Installations started for one version and when the last one started ("0.22.3 2
/// 1795000000", seconds since 1970; before 0.99.9 without the time), in the data
/// folder: the service starts again on the old program when one did not go through.
const ATTEMPTS_FILE: &str = "update-attempts";
/// From the second attempt at the same version the app says something stops it.
const BLOCKED_AFTER: u32 = 2;

/// Checks for updates until `stop` is set.
pub fn spawn(stop: &'static AtomicBool) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("updates".into())
        .spawn(move || {
            forget_installed(&config::data_dir());
            let mut next = Instant::now() + FIRST_CHECK;
            while !stop.load(Ordering::Relaxed) {
                if Instant::now() < next {
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
                next = Instant::now()
                    + match check_and_apply(stop) {
                        Ok(wait) => wait,
                        Err(e) => {
                            warn!("update check failed: {e:#}");
                            RETRY
                        }
                    };
            }
        })
        .ok()
}

/// Returns how long to wait before the next check.
fn check_and_apply(stop: &AtomicBool) -> Result<Duration> {
    let service = ServiceConfig::load()?;
    let server = nuvira_transport::signal::server_or_public(&service.server);
    let base = nuvira_update::update_base(server, service.server_ws.as_deref());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (manifest, stale) = rt.block_on(nuvira_update::check_offer(
        &base,
        &nuvira_update::PUBLIC_KEYS,
        nuvira_update::platform(),
    ))?;
    // The service's agent tells the app (nuvira_update::STALE_FILE).
    nuvira_update::record_stale(&config::data_dir(), stale.as_ref());
    let Some(manifest) = manifest else {
        // Up to date (also right after an update that went through).
        let _ = std::fs::remove_file(config::data_dir().join(ATTEMPTS_FILE));
        let _ = std::fs::remove_file(config::data_dir().join(nuvira_update::BLOCKED_FILE));
        return Ok(INTERVAL);
    };
    info!("version {} available (this is {})", manifest.version, nuvira_update::CURRENT);
    let attempts = config::data_dir().join(ATTEMPTS_FILE);
    // The last installation of this version did not go through: not again right away
    // (2026-11-29: every 3 minutes for 22 hours, stopping the service each time).
    if let Some(at) = next_try(&attempts, &manifest.version, now_secs()) {
        let wait = Duration::from_secs(at.saturating_sub(now_secs()));
        info!(
            "version {} did not install at the last attempt: next attempt in {} minutes",
            manifest.version,
            wait.as_secs().div_ceil(60)
        );
        return Ok(wait.min(INTERVAL));
    }

    let dir = config::update_dir();
    std::fs::create_dir_all(&dir)?;
    // Always the same name: an antivirus that trusts programs by path (Kaspersky
    // Anti-Ransomware Tool takes single files only) can be told once for every version.
    let program = dir.join(UPDATE_EXE);
    clean(&dir, &program);
    if rt.block_on(nuvira_update::download_unless_cached(&base, &manifest, &program))? {
        info!("version {} downloaded and checked", manifest.version);
    }

    // Not in the middle of someone's work: wait for the session to end.
    let busy = config::busy_path();
    if busy.exists() {
        info!("session in progress: the update waits for it to end");
        while busy.exists() {
            if stop.load(Ordering::Relaxed) {
                return Ok(INTERVAL);
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    let attempt = count_attempt(&attempts, &manifest.version, now_secs());
    info!("installing version {} (attempt {attempt})", manifest.version);
    if attempt >= BLOCKED_AFTER {
        warn!("version {} did not install before: something on this PC may stop it", manifest.version);
        let _ = std::fs::write(config::data_dir().join(nuvira_update::BLOCKED_FILE), &manifest.version);
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).open(config::update_log())?;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    // It outlives this service, which it stops.
    Command::new(&program)
        .args(["service", "update"])
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .with_context(|| format!("starting {}", program.display()))?;
    // If it goes through this service is replaced before then; if not, this is when
    // the next check finds the attempt and waits (see `next_try`).
    Ok(FIRST_CHECK)
}

/// Removes the blocked mark and the attempts once their version (or a later one) is
/// installed, also by hand from the website: the app must not keep saying that the
/// version it runs could not be installed until the first check, 2 minutes later.
fn forget_installed(dir: &Path) {
    let blocked = dir.join(nuvira_update::BLOCKED_FILE);
    let Ok(text) = std::fs::read_to_string(&blocked) else { return };
    if !nuvira_update::newer(text.trim(), nuvira_update::CURRENT) {
        info!("version {} is installed: the update is no longer blocked", text.trim());
        let _ = std::fs::remove_file(&blocked);
        let _ = std::fs::remove_file(dir.join(ATTEMPTS_FILE));
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Version, installations started and when the last one started (0 if not written).
fn read_attempts(path: &Path) -> Option<(String, u32, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut fields = text.split_whitespace();
    let version = fields.next()?.to_string();
    let count = fields.next()?.parse().ok()?;
    let at = fields.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    Some((version, count, at))
}

/// Wait after `failed` installations of the same version that did not go through:
/// 1, 2, 4, then 6 hours (at most 4 attempts a day after the first day).
fn backoff(failed: u32) -> Duration {
    match failed {
        0 => Duration::ZERO,
        n => Duration::from_secs(3600 << (n - 1).min(3)).min(INTERVAL),
    }
}

/// When `version` may be installed again, if not yet at `now`. A different version
/// (or no file) may be installed at once.
fn next_try(path: &Path, version: &str, now: u64) -> Option<u64> {
    let (v, count, at) = read_attempts(path)?;
    let next = at.saturating_add(backoff(count).as_secs());
    (v == version && next > now).then_some(next)
}

/// Counts one more installation of `version` in `path`, started at `now`, and returns
/// how many there were.
fn count_attempt(path: &Path, version: &str, now: u64) -> u32 {
    let count = match read_attempts(path) {
        Some((v, n, _)) if v == version => n + 1,
        _ => 1,
    };
    let _ = std::fs::write(path, format!("{version} {count} {now}"));
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    // The second installation of the same version says the first did not go
    // through; a new version starts again from one.
    #[test]
    fn attempts_per_version() {
        let path = std::env::temp_dir().join(format!("nuvira-attempts-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(count_attempt(&path, "0.22.3", 10), 1);
        assert_eq!(count_attempt(&path, "0.22.3", 20), BLOCKED_AFTER);
        assert_eq!(count_attempt(&path, "0.22.3", 30), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0.22.3 3 30");
        assert_eq!(count_attempt(&path, "0.22.4", 40), 1);
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(count_attempt(&path, "0.22.4", 50), 1);
        // Written by a service before 0.99.9.
        std::fs::write(&path, "0.22.4 2").unwrap();
        assert_eq!(count_attempt(&path, "0.22.4", 60), 3);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn backoff_schedule() {
        let hours = |n| backoff(n).as_secs() / 3600;
        assert_eq!((0..7).map(hours).collect::<Vec<_>>(), [0, 1, 2, 4, 6, 6, 6]);
        assert_eq!(hours(u32::MAX), 6);
    }

    // After an installation that did not go through the same version waits, also for a
    // service started again (the file is all it has); a new version does not.
    #[test]
    fn failed_attempt_waits_across_restarts() {
        let path = std::env::temp_dir().join(format!("nuvira-backoff-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let start = 1_795_000_000;
        assert_eq!(next_try(&path, "0.99.9", start), None);
        count_attempt(&path, "0.99.9", start);
        // The service, started again, checks 2 minutes later: 1 hour after the attempt.
        assert_eq!(next_try(&path, "0.99.9", start + 120), Some(start + 3600));
        assert_eq!(next_try(&path, "0.99.9", start + 3600), None);
        assert_eq!(next_try(&path, "0.99.10", start + 120), None);
        count_attempt(&path, "0.99.9", start + 3600);
        assert_eq!(next_try(&path, "0.99.9", start + 3700), Some(start + 3 * 3600));
        count_attempt(&path, "0.99.9", start + 3 * 3600);
        count_attempt(&path, "0.99.9", start + 7 * 3600);
        assert_eq!(next_try(&path, "0.99.9", start + 7 * 3600), Some(start + 13 * 3600));
        // A file of before 0.99.9 has no time: tried at once.
        std::fs::write(&path, "0.99.9 5").unwrap();
        assert_eq!(next_try(&path, "0.99.9", start), None);
        let _ = std::fs::remove_file(&path);
    }

    // A version installed by hand from the website is no longer "blocked"; a newer
    // one still is.
    #[test]
    fn installed_version_is_not_blocked() {
        let dir = std::env::temp_dir().join(format!("nuvira-blocked-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (blocked, attempts) = (dir.join(nuvira_update::BLOCKED_FILE), dir.join(ATTEMPTS_FILE));
        std::fs::write(&blocked, nuvira_update::CURRENT).unwrap();
        std::fs::write(&attempts, format!("{} 2", nuvira_update::CURRENT)).unwrap();
        forget_installed(&dir);
        assert!(!blocked.exists() && !attempts.exists());
        std::fs::write(&blocked, "999.0.0").unwrap();
        std::fs::write(&attempts, "999.0.0 2").unwrap();
        forget_installed(&dir);
        assert!(blocked.exists() && attempts.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Removes older downloads (and the one that installed this version).
fn clean(dir: &Path, keep: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path() != keep {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
