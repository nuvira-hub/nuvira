//! System tools of a session without (or besides) the screen: the processes,
//! the services and the system logs of this computer (docs/internal S2 in
//! nuvira-pro). The agent serves them on `StreamOpen.system`
//! (`SystemRequest` → `SystemAnswer`, proto/nuvira/v1/session.proto).
//!
//! THIS FILE IS THE CONTRACT between this crate and the agent: the signatures
//! below must not change without updating both sides.
//!
//! - Every function blocks (system calls, `journalctl`, `log show`…): the agent
//!   calls them in `tokio::task::spawn_blocking`.
//! - Errors are translation keys of the apps ("@key" or "@key: detail"):
//!   `@system.not_found` (no such process / service), `@system.changed` (the
//!   process ID now belongs to another process), `@system.denied` (the agent's
//!   account may not do it: e.g. a system service from the Linux user service),
//!   `@system.unsupported` (not on this system), `@system.failed: <detail>`.
//! - What the agent's account cannot change is reported as such in the lists
//!   (`can_end`, `can_change`), never left to fail silently.
//! - Nothing here logs command lines, log messages or other contents: only
//!   counts, names and errors.

use nuvira_proto::v1::{LogEntries, LogQuery, ProcessEnd, ProcessList, ServiceAction, ServiceList};

mod common;
mod processes;

#[cfg(any(target_os = "linux", test))]
mod linux;
#[cfg(any(target_os = "macos", test))]
mod macos;
#[cfg(windows)]
mod win;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(windows)]
use win as os;

/// Other systems: processes through sysinfo only.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod os {
    pub mod services {
        use crate::{Error, common};
        use nuvira_proto::v1::{ServiceAction, ServiceList};
        pub fn list() -> Result<ServiceList, Error> {
            Err(common::unsupported())
        }
        pub fn action(_: &ServiceAction) -> Result<String, Error> {
            Err(common::unsupported())
        }
    }
    pub mod logs {
        use crate::{Error, common};
        use nuvira_proto::v1::{LogEntries, LogQuery};
        pub fn query(_: &LogQuery) -> Result<LogEntries, Error> {
            Err(common::unsupported())
        }
    }
}

/// An error to send to the viewer: an "@key" text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// The processes of the computer. Keep one per session: the CPU use of a list
/// is measured since the previous list.
pub struct Processes {
    inner: processes::Lister,
}

impl Processes {
    pub fn new() -> Self {
        Self { inner: processes::Lister::new() }
    }

    /// The processes now.
    pub fn list(&mut self) -> ProcessList {
        self.inner.list()
    }
}

impl Default for Processes {
    fn default() -> Self {
        Self::new()
    }
}

/// Ends a process (`req.started` must match: a reused ID is `@system.changed`).
/// Returns the process's name, for the notice shown to the person at the PC.
///
/// Not forced, it asks the process to close and waits up to 5 seconds: when it
/// is still running then, the answer is `@system.failed: still running` (the
/// viewer can then offer to end it by force). On Windows a process without
/// windows cannot be asked: it is ended at once (as `ProcessEnd` says).
pub fn end_process(req: &ProcessEnd) -> Result<String, Error> {
    processes::end(req)
}

/// The services of the computer (Windows SCM, systemd system and user units,
/// launchd system and gui domains).
pub fn services() -> Result<ServiceList, Error> {
    os::services::list()
}

/// Starts, stops, restarts a service or changes its start (Windows). Returns
/// its display name, for the notice shown to the person at the PC.
pub fn service_action(action: &ServiceAction) -> Result<String, Error> {
    if common::is_own_service(&action.name) {
        return Err(common::denied());
    }
    if !matches!(action.action.as_str(), "start" | "stop" | "restart" | "set_start") {
        return Err(common::failed("unknown action"));
    }
    os::services::action(action)
}

/// Entries of a system log, newest first (`LogQuery` in session.proto).
pub fn logs(query: &LogQuery) -> Result<LogEntries, Error> {
    os::logs::query(query)
}
