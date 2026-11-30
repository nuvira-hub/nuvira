//! macOS: launchd services (through `launchctl`) and the unified log (through
//! `log show`). The parsers are built everywhere, for the tests.
//!
//! NOT TRIED on a Mac yet: written from the man pages (launchctl(1), log(1)).

pub mod parse;

#[cfg(target_os = "macos")]
pub mod logs;
#[cfg(target_os = "macos")]
pub mod services;
