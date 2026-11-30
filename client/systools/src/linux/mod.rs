//! Linux: systemd services (system and the user's units, through `systemctl`)
//! and the journal (through `journalctl`). The parsers are built everywhere,
//! for the tests.

pub mod parse;

#[cfg(target_os = "linux")]
pub mod logs;
#[cfg(target_os = "linux")]
pub mod services;
