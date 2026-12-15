//! macOS: `diskutil` (no rights needed). SMARTStatus is all macOS tells
//! without third-party drivers: no temperature, wear nor hours.
//! Tried on a Mac on 2026-12-02 (APPLE SSD, healthy).

use std::process::Command;

use nuvira_proto::v1::DiskHealth;

use super::macos_parse;

fn diskutil(args: &[&str]) -> Result<Vec<u8>, String> {
    let out = Command::new("/usr/sbin/diskutil").args(args).output().map_err(|e| format!("diskutil: {e}"))?;
    if !out.status.success() {
        return Err(format!("diskutil {}: {}", args.join(" "), out.status));
    }
    Ok(out.stdout)
}

pub(super) fn read() -> Result<Vec<DiskHealth>, String> {
    let names = macos_parse::whole_disks(&diskutil(&["list", "-plist", "physical"])?)?;
    let mut out = Vec::new();
    for name in names {
        match diskutil(&["info", "-plist", &name]).and_then(|info| macos_parse::disk(&name, &info)) {
            Ok(d) => out.push(d),
            Err(e) => tracing::debug!("diagnostics: {name}: {e}"),
        }
    }
    Ok(out)
}
