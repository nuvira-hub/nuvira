//! Error reports, layers 2 and 3 of nuvira-pro docs/internal/55-error-reports.md:
//! the crash files written by `nuvira-crashlog` sent, filtered, only when error
//! reports are on.
//!
//! - [`consent`]: the person's choice (`error-reports.json` in the data folder,
//!   one file read by every program; the service's agent keeps the machine's
//!   copy in its own data folder) and the administrator's rules above it
//!   (policies of the computer, then the rules of a NuviraHub Pro server).
//! - [`filter`]: what leaves the computer never has the user's name, the
//!   computer's name, paths of the user's folders, file names, addresses, IDs or
//!   e-mail addresses.
//! - [`report`]: a crash file read back, filtered, as the message for the
//!   device's server.
//! - [`queue`]: which crash files went where (markers in `crashes/sent`), retries
//!   with a growing wait, the files deleted on request.
//! - [`sentry`]: the copy for the NuviraHub developers (GlitchTip, Sentry's
//!   `store` API), only with its own consent.

pub mod consent;
pub mod filter;
mod http;
pub mod queue;
pub mod report;
pub mod sentry;

use std::path::{Path, PathBuf};

pub use consent::{Choice, Effective, Rule, Rules};
pub use report::Report;

/// The crash folder of a data folder.
pub fn crash_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(nuvira_crashlog::FOLDER)
}

/// The feature a server announces (`Registered.features`) when it keeps error reports.
pub const SERVER_FEATURE: &str = "error_reports";

/// Sends to the project's collector the crash files of `data_dir` not sent there
/// yet, when `effective` allows it; marks each one sent, or waits longer before
/// the next attempt after a failure. Returns how many went.
pub async fn send_to_project(data_dir: &Path, effective: &Effective, installation: &str) -> usize {
    if !effective.project {
        return 0;
    }
    let Some(dsn) = sentry::Dsn::configured() else {
        return 0;
    };
    let dir = crash_dir(data_dir);
    let scrub = filter::Scrub::here();
    let mut sent = 0;
    for path in queue::due(&dir, queue::Leg::Project) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else { continue };
        let Some(_claim) = queue::Claim::take(&dir, &name, queue::Leg::Project) else { continue };
        let Some(report) = Report::read(&path).map(|r| r.filtered(&scrub)) else {
            // Not a crash file of ours (cut short, edited): never sent.
            queue::mark_sent(&dir, &name, queue::Leg::Project);
            continue;
        };
        match sentry::send(&dsn, &report, installation).await {
            Ok(()) => {
                tracing::info!(file = name, "error report sent to the NuviraHub developers");
                queue::mark_sent(&dir, &name, queue::Leg::Project);
                sent += 1;
            }
            Err(e) => {
                let wait = queue::failed(&dir, &name, queue::Leg::Project);
                tracing::warn!(
                    file = name,
                    "error report not sent to the NuviraHub developers: {e:#}; next try in {} s",
                    wait.as_secs()
                );
            }
        }
    }
    sent
}

/// The crash files of `data_dir` still to give to the device's server, read and
/// filtered (oldest first), each with its file name.
pub fn for_server(data_dir: &Path) -> Vec<(String, Report)> {
    let dir = crash_dir(data_dir);
    let scrub = filter::Scrub::here();
    let mut out = Vec::new();
    for path in queue::due(&dir, queue::Leg::Server) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else { continue };
        match Report::read(&path) {
            Some(report) => out.push((name, report.filtered(&scrub))),
            None => queue::mark_sent(&dir, &name, queue::Leg::Server),
        }
    }
    out
}

/// A server name is NuviraHub's public server: its reports would reach the
/// project without the separate consent, so nothing goes there as "the device's
/// own server".
pub fn is_public_server(server: &str) -> bool {
    let host = server.trim().trim_end_matches('.');
    let host = host.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map_or(host, |(h, _)| h);
    host.is_empty()
        || host.eq_ignore_ascii_case("nuvirahub.dev")
        || host.to_ascii_lowercase().ends_with(".nuvirahub.dev")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_server_names() {
        assert!(is_public_server(""));
        assert!(is_public_server("connect.nuvirahub.dev"));
        assert!(is_public_server("CONNECT.nuvirahub.dev:21116"));
        assert!(!is_public_server("nuvira.example.com"));
        assert!(!is_public_server("127.0.0.1:21116"));
        assert!(!is_public_server("nuvirahub.dev.example.com"));
    }
}
