//! Pending operating system updates from the system's own last check: Windows
//! Update Agent (offline search), Linux PackageKit or `apt-check`, macOS
//! Software Update preferences. Never an online search nor a cache refresh.

use std::time::{Duration, Instant};

use nuvira_proto::v1::Updates;

#[cfg(any(target_os = "linux", test))]
mod linux_parse;
#[cfg(any(target_os = "macos", test))]
mod macos_parse;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod win;

/// Most titles sent, and their length.
pub(crate) const MAX_TITLES: usize = 20;
pub(crate) const MAX_TITLE_CHARS: usize = 200;

const LIMIT: Duration = Duration::from_secs(28);

pub(crate) fn updates(previous: Option<&Updates>, now: i64) -> Updates {
    let started = Instant::now();
    let mut u = crate::timed::run("updates", LIMIT, read).unwrap_or_else(|| Updates {
        error: "the update information did not come in time".into(),
        ..Default::default()
    });
    let ms = started.elapsed().as_millis();
    if u.error.is_empty() {
        tracing::debug!(
            "diagnostics: updates ({}) {} pending, {} security, {} important, reboot {:?} in {ms} ms",
            u.source,
            u.pending,
            u.security,
            u.important,
            u.reboot_required
        );
    } else {
        tracing::info!("diagnostics: updates not readable ({ms} ms): {}", u.error);
    }
    carry(&mut u, previous, now);
    u
}

/// `security_since` / `reboot_since`: kept from the previous result while
/// still pending, `now` when they start, 0 when none. Not known this time
/// (read failed / reboot "") keeps the previous value.
fn carry(u: &mut Updates, previous: Option<&Updates>, now: i64) {
    let read_failed = u.source.is_empty() && !u.error.is_empty();
    let prev_security = previous.map_or(0, |p| p.security_since);
    let prev_reboot = previous.map_or(0, |p| p.reboot_since);
    u.security_since = if read_failed {
        prev_security
    } else if u.security > 0 {
        if prev_security > 0 && prev_security <= now { prev_security } else { now }
    } else {
        0
    };
    u.reboot_since = match u.reboot_required.as_str() {
        "yes" => {
            if prev_reboot > 0 && prev_reboot <= now {
                prev_reboot
            } else {
                now
            }
        }
        "no" => 0,
        _ => prev_reboot,
    };
}

/// Titles, security first, at most [`MAX_TITLES`] of [`MAX_TITLE_CHARS`].
pub(crate) fn titles(security: Vec<String>, other: Vec<String>) -> Vec<String> {
    security
        .into_iter()
        .chain(other)
        .filter(|t| !t.trim().is_empty())
        .take(MAX_TITLES)
        .map(|t| crate::timed::cut(t.trim(), MAX_TITLE_CHARS))
        .collect()
}

#[cfg(windows)]
fn read() -> Updates {
    win::read()
}

#[cfg(target_os = "linux")]
fn read() -> Updates {
    linux::read()
}

#[cfg(target_os = "macos")]
fn read() -> Updates {
    macos::read()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn read() -> Updates {
    Updates { error: "not supported on this system".into(), ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(security: u32, reboot: &str) -> Updates {
        Updates {
            source: "apt".into(),
            pending: security + 3,
            security,
            reboot_required: reboot.into(),
            ..Default::default()
        }
    }

    #[test]
    fn since_starts_carries_and_clears() {
        let mut first = read(2, "yes");
        carry(&mut first, None, 1000);
        assert_eq!((first.security_since, first.reboot_since), (1000, 1000));

        let mut second = read(1, "yes");
        carry(&mut second, Some(&first), 5000);
        assert_eq!((second.security_since, second.reboot_since), (1000, 1000));

        let mut third = read(0, "no");
        carry(&mut third, Some(&second), 9000);
        assert_eq!((third.security_since, third.reboot_since), (0, 0));

        let mut fourth = read(3, "yes");
        carry(&mut fourth, Some(&third), 12_000);
        assert_eq!((fourth.security_since, fourth.reboot_since), (12_000, 12_000));
    }

    #[test]
    fn unknown_keeps_previous() {
        let prev = Updates {
            security: 2,
            security_since: 1000,
            reboot_required: "yes".into(),
            reboot_since: 1500,
            ..Default::default()
        };
        let mut failed = Updates { error: "PackageKit not available".into(), ..Default::default() };
        carry(&mut failed, Some(&prev), 9000);
        assert_eq!((failed.security_since, failed.reboot_since), (1000, 1500));

        let mut reboot_unknown = read(2, "");
        carry(&mut reboot_unknown, Some(&prev), 9000);
        assert_eq!((reboot_unknown.security_since, reboot_unknown.reboot_since), (1000, 1500));

        // A previous value from the future (clock change) restarts.
        let mut later = read(1, "yes");
        carry(&mut later, Some(&prev), 500);
        assert_eq!((later.security_since, later.reboot_since), (500, 500));
    }

    #[test]
    fn titles_security_first_and_cut() {
        let long = "x".repeat(300);
        let t = titles(vec!["sec".into(), long], (0..30).map(|i| format!("u{i}")).collect());
        assert_eq!(t.len(), MAX_TITLES);
        assert_eq!(t[0], "sec");
        assert_eq!(t[1].chars().count(), MAX_TITLE_CHARS);
        assert_eq!(t[2], "u0");
    }
}
