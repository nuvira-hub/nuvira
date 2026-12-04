//! Physical disks' health: Windows Storage API (WMI), Linux udisks2 (D-Bus),
//! macOS `diskutil`. Read-only: never a SMART refresh nor a self-test.

use std::time::{Duration, Instant};

use nuvira_proto::v1::DiskHealth;

#[cfg(any(target_os = "linux", test))]
mod linux_map;
#[cfg(any(target_os = "macos", test))]
mod macos_parse;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod win;

pub(crate) const OK: &str = "ok";
#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
pub(crate) const WARNING: &str = "warning";
pub(crate) const FAILING: &str = "failing";
pub(crate) const UNKNOWN: &str = "unknown";

/// Wear (percentage of rated life used) from which a disk is "warning".
#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
pub(crate) const WEAR_WARNING: u32 = 90;

const LIMIT: Duration = Duration::from_secs(25);

pub(crate) fn disks() -> Vec<DiskHealth> {
    let started = Instant::now();
    let read = crate::timed::run("disks", LIMIT, read);
    let ms = started.elapsed().as_millis();
    match read {
        Some(Ok(mut disks)) => {
            disks.sort_by(|a, b| a.name.cmp(&b.name));
            let not_ok = disks.iter().filter(|d| d.state != OK).count();
            tracing::debug!("diagnostics: {} disks ({not_ok} not ok) in {ms} ms", disks.len());
            disks
        }
        Some(Err(e)) => {
            tracing::info!("diagnostics: disks not readable ({ms} ms): {e}");
            Vec::new()
        }
        None => Vec::new(),
    }
}

#[cfg(windows)]
fn read() -> Result<Vec<DiskHealth>, String> {
    win::read()
}

#[cfg(target_os = "linux")]
fn read() -> Result<Vec<DiskHealth>, String> {
    linux::read()
}

#[cfg(target_os = "macos")]
fn read() -> Result<Vec<DiskHealth>, String> {
    macos::read()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn read() -> Result<Vec<DiskHealth>, String> {
    Err("not supported on this system".into())
}

/// A model name or device of a virtual machine's disk.
pub(crate) fn is_virtual(model: &str, device: &str) -> bool {
    let m = model.to_ascii_lowercase();
    ["qemu", "virtio", "vbox", "vmware", "virtual", "xen "].iter().any(|k| m.contains(k))
        || device.starts_with("/dev/vd")
        || device.starts_with("/dev/xvd")
}

/// Raises "ok" to "warning" for wear or media errors a disk reports.
#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
pub(crate) fn refine(d: &mut DiskHealth) {
    if d.state == OK && (d.wear_percent >= WEAR_WARNING || d.media_errors > 0) {
        d.state = WARNING.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_disks() {
        assert!(is_virtual("QEMU HARDDISK", "/dev/sda"));
        assert!(is_virtual("Msft Virtual Disk", ""));
        assert!(is_virtual("", "/dev/vda"));
        assert!(!is_virtual("Samsung SSD 870 EVO 500GB", "/dev/sda"));
    }

    #[test]
    fn refine_wear_and_errors() {
        let mut d = DiskHealth { state: OK.into(), wear_percent: 90, ..Default::default() };
        refine(&mut d);
        assert_eq!(d.state, WARNING);
        let mut d = DiskHealth { state: OK.into(), media_errors: 1, ..Default::default() };
        refine(&mut d);
        assert_eq!(d.state, WARNING);
        let mut d = DiskHealth { state: UNKNOWN.into(), media_errors: 1, ..Default::default() };
        refine(&mut d);
        assert_eq!(d.state, UNKNOWN);
        let mut d = DiskHealth { state: OK.into(), wear_percent: 12, ..Default::default() };
        refine(&mut d);
        assert_eq!(d.state, OK);
    }
}
