//! Parsers of `systemctl` and `journalctl` output.
//!
//! `systemctl show -p …` (key=value blocks separated by an empty line) is used
//! rather than `--output=json`: the JSON output of the list commands is recent
//! and its fields changed between versions, while `show` has been stable for a
//! decade (Ubuntu 22.04 has systemd 249, RHEL 8 has 239). D-Bus (zbus) would
//! give the same data but needs one property call per unit for `MainPID`.

use nuvira_proto::v1::{LogEntry, ServiceInfo};
use std::collections::HashMap;

/// The properties read with `systemctl show -p`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const PROPERTIES: &str = "Id,Description,LoadState,ActiveState,SubState,MainPID,UnitFileState";

/// The blocks of `systemctl show`.
pub fn show_blocks(out: &str) -> Vec<HashMap<String, String>> {
    let mut blocks = Vec::new();
    let mut cur = HashMap::new();
    for line in out.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                blocks.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            cur.insert(k.to_string(), v.to_string());
        }
    }
    if !cur.is_empty() {
        blocks.push(cur);
    }
    blocks
}

/// The service names of `list-unit-files --no-legend` and `list-units --all
/// --no-legend --plain` (the loaded ones: instances, generated and transient
/// units), without templates ("x@.service"), sorted and once each.
pub fn unit_names(unit_files: &str, units: &str) -> Vec<String> {
    let mut names: Vec<String> = unit_files
        .lines()
        .chain(units.lines())
        .filter_map(|l| l.split_whitespace().find(|t| *t != "\u{25cf}" && *t != "*"))
        .filter(|n| n.ends_with(".service") && !n.ends_with("@.service"))
        .map(str::to_string)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// A service of a `show` block; `None` for a unit that does not exist.
pub fn service(p: &HashMap<String, String>, scope: &str, can_change: bool) -> Option<ServiceInfo> {
    let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
    let name = get("Id");
    if name.is_empty() || get("LoadState") == "not-found" {
        return None;
    }
    let state = match get("ActiveState") {
        "active" | "reloading" | "refreshing" => "running",
        "activating" => "starting",
        "deactivating" => "stopping",
        "failed" => "failed",
        "inactive" | "maintenance" => "stopped",
        _ => "unknown",
    };
    // "disabled" units still start when asked (Windows "manual"); masked ones never.
    let start = match get("UnitFileState") {
        "enabled" | "enabled-runtime" | "linked" | "linked-runtime" | "alias" => "auto",
        "disabled" | "static" | "indirect" | "generated" | "transient" => "manual",
        "masked" | "masked-runtime" => "disabled",
        _ => "",
    };
    let description = get("Description");
    Some(ServiceInfo {
        name: name.to_string(),
        display_name: if description.is_empty() { name.to_string() } else { description.to_string() },
        description: String::new(),
        state: state.into(),
        start: start.into(),
        scope: scope.into(),
        can_change: can_change && !crate::common::is_own_service(name),
        pid: get("MainPID").parse().unwrap_or(0),
    })
}

/// journald PRIORITY (syslog 0 emerg … 7 debug) as the proto's level.
pub fn journal_level(priority: u32) -> u32 {
    match priority {
        0..=3 => 1,
        4 => 2,
        5 | 6 => 3,
        _ => 4,
    }
}

/// A journal field: a string, or bytes (an array of numbers) when not UTF-8.
fn field(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(a) => {
            let bytes: Vec<u8> = a.iter().filter_map(|b| b.as_u64().map(|b| b as u8)).collect();
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        _ => None,
    }
}

/// One line of `journalctl -o json`.
pub fn journal_entry(line: &str) -> Option<LogEntry> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let o = v.as_object()?;
    let get = |k: &str| o.get(k).and_then(field).filter(|s| !s.is_empty());
    let micros: i64 = get("__REALTIME_TIMESTAMP")?.parse().ok()?;
    let priority = get("PRIORITY").and_then(|p| p.parse().ok()).unwrap_or(6);
    let source = get("SYSLOG_IDENTIFIER")
        .or_else(|| get("_SYSTEMD_UNIT"))
        .or_else(|| get("_SYSTEMD_USER_UNIT"))
        .or_else(|| get("_COMM"))
        .unwrap_or_default();
    Some(LogEntry {
        time_ms: micros / 1000,
        level: journal_level(priority),
        source,
        event_id: 0,
        message: get("MESSAGE").unwrap_or_default().trim_end().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOW: &str = "Id=cron.service\nDescription=Regular background program processing daemon\n\
LoadState=loaded\nActiveState=active\nSubState=running\nUnitFileState=enabled\nMainPID=1107\n\n\
Id=crond.service\nDescription=crond.service\nLoadState=not-found\nActiveState=inactive\nSubState=dead\n\
UnitFileState=\nMainPID=0\n\nId=bad.service\nDescription=Broken\nLoadState=loaded\nActiveState=failed\n\
SubState=failed\nUnitFileState=disabled\nMainPID=0\n\nId=nuvira-agent.service\nDescription=NuviraHub\n\
LoadState=loaded\nActiveState=activating\nSubState=start\nUnitFileState=masked\nMainPID=0\n";

    #[test]
    fn systemctl_show() {
        let blocks = show_blocks(SHOW);
        assert_eq!(blocks.len(), 4);
        let s: Vec<ServiceInfo> = blocks.iter().filter_map(|b| service(b, "system", true)).collect();
        assert_eq!(s.len(), 3, "not-found units are left out");
        assert_eq!(
            (
                s[0].name.as_str(),
                s[0].display_name.as_str(),
                s[0].state.as_str(),
                s[0].start.as_str(),
                s[0].pid
            ),
            ("cron.service", "Regular background program processing daemon", "running", "auto", 1107)
        );
        assert!(s[0].can_change);
        assert_eq!((s[1].state.as_str(), s[1].start.as_str()), ("failed", "manual"));
        assert_eq!(
            (s[2].state.as_str(), s[2].start.as_str(), s[2].can_change),
            ("starting", "disabled", false)
        );
    }

    #[test]
    fn unit_lists() {
        let files = "cron.service                         enabled         enabled\n\
                     getty@.service                       enabled         enabled\n\
                     ssh.service disabled enabled\n";
        let units = "cron.service loaded active running Cron\n\
                     \u{25cf} bad.service loaded failed failed Broken\n\
                     getty@tty1.service loaded active running Getty on tty1\n";
        assert_eq!(
            unit_names(files, units),
            ["bad.service", "cron.service", "getty@tty1.service", "ssh.service"]
        );
    }

    #[test]
    fn journal_lines() {
        let line = r#"{"_SYSTEMD_SLICE":"-.slice","SYSLOG_IDENTIFIER":"systemd","MESSAGE":"Started session-57.scope.","_COMM":"systemd","PRIORITY":"6","__REALTIME_TIMESTAMP":"1796072194959129","_PID":"1"}"#;
        let e = journal_entry(line).unwrap();
        assert_eq!(
            (e.time_ms, e.level, e.source.as_str(), e.message.as_str(), e.event_id),
            (1_796_072_194_959, 3, "systemd", "Started session-57.scope.", 0)
        );
        let bytes = r#"{"MESSAGE":[104,105,255],"PRIORITY":"3","_COMM":"x","__REALTIME_TIMESTAMP":"1000"}"#;
        let e = journal_entry(bytes).unwrap();
        assert_eq!((e.message.as_str(), e.level, e.source.as_str(), e.time_ms), ("hi\u{fffd}", 1, "x", 1));
        assert!(journal_entry("Hint: something").is_none());
        assert_eq!([0, 3, 4, 5, 6, 7].map(journal_level), [1, 1, 2, 3, 3, 4]);
    }
}
