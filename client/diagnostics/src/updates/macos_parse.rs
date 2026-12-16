//! `/Library/Preferences/com.apple.SoftwareUpdate.plist` → [`Updates`] (pure,
//! tested on every system with a sample). macOS writes there what its own
//! background check found, and in `InstallDateDictionary` when each macOS
//! build was installed. The last install also comes from
//! `/Library/Receipts/InstallHistory.plist` ([`last_update_install`]), where
//! Software Update records every update it installed (Safari, Command Line
//! Tools, security responses...).

use nuvira_proto::v1::Updates;
use plist::Value;

pub(crate) fn parse(data: &[u8]) -> Result<Updates, String> {
    let v = Value::from_reader(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
    let d = v.as_dictionary().ok_or("not a dictionary")?;
    let mut u = Updates { source: "macos".into(), ..Default::default() };
    let (mut sec_titles, mut other_titles) = (Vec::new(), Vec::new());
    let recommended = d.get("RecommendedUpdates").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    for item in recommended {
        let Some(item) = item.as_dictionary() else { continue };
        let text = |k: &str| item.get(k).and_then(Value::as_string).unwrap_or("").trim().to_string();
        let name = text("Display Name");
        let title = match text("Display Version") {
            v if v.is_empty() || name.contains(&v) => name.clone(),
            v => format!("{name} {v}"),
        };
        // "Background Security Improvement", "Rapid Security Response", ...
        if name.to_ascii_lowercase().contains("security") {
            u.security += 1;
            sec_titles.push(title);
        } else {
            other_titles.push(title);
        }
    }
    let available =
        d.get("LastRecommendedUpdatesAvailable").and_then(Value::as_unsigned_integer).unwrap_or(0) as u32;
    u.pending = available.max(recommended.len() as u32);
    u.titles = super::titles(sec_titles, other_titles);
    let date = |k: &str| d.get(k).map_or(0, unix_seconds);
    u.last_check = date("LastSuccessfulDate").max(date("LastFullSuccessfulDate"));
    // Before 2026-12-16 never read: the console said "Last installation: unknown".
    u.last_install = d
        .get("InstallDateDictionary")
        .and_then(Value::as_dictionary)
        .map(|builds| builds.values().map(unix_seconds).max().unwrap_or(0))
        .unwrap_or(0);
    Ok(u)
}

/// The last update Software Update installed, from `InstallHistory.plist`
/// (unix seconds, 0 none): the entries of `softwareupdated` (or of the
/// `softwareupdate` command, or "Software Update" on older systems), not the
/// packages of other installers.
pub(crate) fn last_update_install(data: &[u8]) -> i64 {
    let Ok(Value::Array(entries)) = Value::from_reader(std::io::Cursor::new(data)) else { return 0 };
    entries
        .iter()
        .filter_map(Value::as_dictionary)
        .filter(|e| {
            let process = e.get("processName").and_then(Value::as_string).unwrap_or("");
            process.eq_ignore_ascii_case("softwareupdated")
                || process.eq_ignore_ascii_case("softwareupdate")
                || process == "Software Update"
        })
        .filter_map(|e| e.get("date"))
        .map(unix_seconds)
        .max()
        .unwrap_or(0)
}

fn unix_seconds(v: &Value) -> i64 {
    v.as_date()
        .and_then(|t| std::time::SystemTime::from(t).duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |s| s.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>LastAttemptSystemVersion</key><string>15.1 (24B83)</string>
  <key>LastFullSuccessfulDate</key><date>2024-11-20T08:00:00Z</date>
  <key>LastRecommendedUpdatesAvailable</key><integer>2</integer>
  <key>LastSuccessfulDate</key><date>2024-11-21T09:30:00Z</date>
  <key>InstallDateDictionary</key>
  <dict>
    <key>24A335</key><date>2024-10-01T10:00:00Z</date>
    <key>24B83</key><date>2024-11-02T18:20:00Z</date>
  </dict>
  <key>RecommendedUpdates</key>
  <array>
    <dict>
      <key>Display Name</key><string>macOS Sequoia 15.1.1</string>
      <key>Display Version</key><string>15.1.1</string>
      <key>Identifier</key><string>MSU_UPDATE_24B91_patch_15.1.1</string>
      <key>Product Key</key><string>072-12345</string>
    </dict>
    <dict>
      <key>Display Name</key><string>Background Security Improvement</string>
      <key>Display Version</key><string>(a)</string>
      <key>Identifier</key><string>BSI</string>
    </dict>
  </array>
</dict></plist>"#;

    #[test]
    fn sample() {
        let u = parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!((u.source.as_str(), u.pending, u.security), ("macos", 2, 1));
        assert_eq!(u.titles, vec!["Background Security Improvement (a)", "macOS Sequoia 15.1.1"]);
        assert_eq!(u.last_check, 1_732_181_400); // 2024-11-21T09:30:00Z
        assert_eq!(u.last_install, 1_730_571_600); // 2024-11-02T18:20:00Z, the newer build
        assert_eq!(u.reboot_required, "");
    }

    #[test]
    fn last_install_from_the_history() {
        // As on the rented Mac (macOS 26.7.4): updates by softwareupdated, packages by installer.
        let history = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><array>
  <dict><key>date</key><date>2026-12-16T03:01:25Z</date><key>displayName</key><string>macOS 26.6.2</string>
    <key>processName</key><string>softwareupdated</string></dict>
  <dict><key>date</key><date>2026-12-16T03:17:02Z</date><key>displayName</key><string>RosettaUpdateAuto</string>
    <key>processName</key><string>softwareupdate</string></dict>
  <dict><key>date</key><date>2026-12-16T03:42:48Z</date><key>displayName</key><string>macOS 26.7.4</string>
    <key>processName</key><string>softwareupdated</string></dict>
  <dict><key>date</key><date>2026-12-16T16:04:30Z</date><key>displayName</key><string></string>
    <key>processName</key><string>installer</string></dict>
</array></plist>"#;
        assert_eq!(last_update_install(history.as_bytes()), 1_797_392_568); // 2026-12-16T03:42:48Z
        let none = r#"<?xml version="1.0"?><plist version="1.0"><array>
  <dict><key>date</key><date>2026-12-16T16:04:30Z</date><key>processName</key><string>installer</string></dict>
</array></plist>"#;
        assert_eq!(last_update_install(none.as_bytes()), 0);
        assert_eq!(last_update_install(b"nope"), 0);
    }

    #[test]
    fn empty_and_bad() {
        let empty = r#"<?xml version="1.0"?><plist version="1.0"><dict>
          <key>LastRecommendedUpdatesAvailable</key><integer>0</integer></dict></plist>"#;
        let u = parse(empty.as_bytes()).unwrap();
        assert_eq!((u.pending, u.security, u.last_check, u.last_install), (0, 0, 0, 0));
        assert!(parse(b"nope").is_err());
    }
}
