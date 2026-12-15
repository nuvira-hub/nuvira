//! macOS: launchd services (through `launchctl`) and the unified log (through
//! `log show`). The parsers are built everywhere, for the tests.
//!
//! Written from the man pages (launchctl(1), log(1)); tried on a Mac mini
//! (macOS 27) on 2026-12-02: processes, launchd services, logs and export.

pub mod parse;

#[cfg(target_os = "macos")]
pub mod logs;
#[cfg(target_os = "macos")]
pub mod services;
