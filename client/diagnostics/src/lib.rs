//! Diagnostics of this computer for the light RMM (NuviraHub Pro, S3 in
//! nuvira-pro docs/internal/50): disk health, pending operating system
//! updates, recent errors of the system log and the installed software. The
//! agent puts the first three in `Inventory` (fields 14-16) and sends the
//! software list in parts (`ClientMessage.software`) when it changes.
//!
//! THIS FILE IS THE CONTRACT between this crate and the agent: the signatures
//! below must not change without updating both sides.
//!
//! Rules:
//! - Read-only, always: no online update search, no cache refresh, no SMART
//!   self-test, never `Win32_Product`; nothing that needs a prompt.
//! - Every function blocks (WMI/COM, D-Bus, commands): the agent calls them in
//!   `tokio::task::spawn_blocking`. None may take more than about 30 s.
//! - What cannot be read is "unknown" / empty with the reason in `error`
//!   where the message has one: never a false alarm.
//! - Nothing is logged but counts, durations and errors (no titles, no
//!   messages, no software names).

use nuvira_proto::v1::{DiskHealth, RecentErrors, SoftwareInventory, SoftwareItem, Updates};

mod disks;
mod timed;
mod updates;
#[cfg(windows)]
mod winwmi;

/// The physical disks' health (Windows Storage API as LocalSystem, Linux
/// udisks2 properties, macOS `diskutil`). Cheap: called with every inventory.
pub fn disks() -> Vec<DiskHealth> {
    disks::disks()
}

/// Pending updates from the system's own last check. `previous` is the
/// result of the last call (kept by the agent across restarts): it carries
/// `security_since` and `reboot_since` forward; `now` is unix seconds.
/// Called every 4 hours.
pub fn updates(previous: Option<&Updates>, now: i64) -> Updates {
    updates::updates(previous, now)
}

/// Errors of the system log in the last 24 hours and automatic services that
/// are not running (through `nuvira_systools`). Called every hour.
pub fn recent_errors() -> RecentErrors {
    todo!("implementation: errors.rs")
}

/// Most entries of a software list.
pub const MAX_SOFTWARE: usize = 5000;

/// The installed software, sorted by (source, name, version, scope), at most
/// [`MAX_SOFTWARE`] entries (true: the list was cut). Called every hour.
pub fn software() -> (Vec<SoftwareItem>, bool) {
    todo!("implementation: software.rs")
}

/// SHA-256 (hex) of a software list as [`software`] returns it.
pub fn software_hash(items: &[SoftwareItem]) -> String {
    let _ = items;
    todo!("implementation: software.rs")
}

/// The messages that carry a list, each encoded at most `max_bytes` (48 KiB
/// for the server's 64 KiB limit), all with the list's hash and their
/// part / parts. An empty list gives one empty part.
pub fn software_parts(items: Vec<SoftwareItem>, truncated: bool, max_bytes: usize) -> Vec<SoftwareInventory> {
    let _ = (items, truncated, max_bytes);
    todo!("implementation: software.rs")
}
