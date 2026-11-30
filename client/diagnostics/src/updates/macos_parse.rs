//! `/Library/Preferences/com.apple.SoftwareUpdate.plist` → [`Updates`] (pure,
//! tested on every system with a sample). macOS writes there what its own
//! background check found.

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
    let date = |k: &str| {
        d.get(k)
            .and_then(Value::as_date)
            .and_then(|t| std::time::SystemTime::from(t).duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |s| s.as_secs() as i64)
    };
    u.last_check = date("LastSuccessfulDate").max(date("LastFullSuccessfulDate"));
    Ok(u)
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
        assert_eq!(u.reboot_required, "");
    }

    #[test]
    fn empty_and_bad() {
        let empty = r#"<?xml version="1.0"?><plist version="1.0"><dict>
          <key>LastRecommendedUpdatesAvailable</key><integer>0</integer></dict></plist>"#;
        let u = parse(empty.as_bytes()).unwrap();
        assert_eq!((u.pending, u.security, u.last_check), (0, 0, 0));
        assert!(parse(b"nope").is_err());
    }
}
