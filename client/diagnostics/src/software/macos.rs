//! macOS: the .app bundles of /Applications (and Utilities) and of the
//! user's ~/Applications, two levels deep, from their Info.plist. NOT TRIED
//! on a Mac yet (only the parser is tested, on every system).

use nuvira_proto::v1::SoftwareItem;

/// The entry of a bundle from its Info.plist (None: not an app).
pub(crate) fn bundle(plist: &[u8], folder_name: &str, scope: &str) -> Option<SoftwareItem> {
    let value = plist::Value::from_reader(std::io::Cursor::new(plist)).ok()?;
    let dict = value.as_dictionary()?;
    let text = |k: &str| dict.get(k).and_then(|v| v.as_string()).unwrap_or("").trim().to_string();
    let name =
        [text("CFBundleDisplayName"), text("CFBundleName"), folder_name.trim_end_matches(".app").to_string()]
            .into_iter()
            .find(|n| !n.is_empty())?;
    let version = match text("CFBundleShortVersionString") {
        v if v.is_empty() => text("CFBundleVersion"),
        v => v,
    };
    Some(SoftwareItem {
        name,
        version,
        publisher: String::new(),
        installed: 0,
        size: 0,
        scope: scope.into(),
        source: "app".into(),
        id: text("CFBundleIdentifier"),
        user_facing: true,
    })
}

#[cfg(target_os = "macos")]
pub fn list() -> Vec<SoftwareItem> {
    use std::path::{Path, PathBuf};
    use std::time::UNIX_EPOCH;

    fn walk(dir: &Path, depth: u32, scope: &str, out: &mut Vec<SoftwareItem>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let path = e.path();
            let file = e.file_name().to_string_lossy().into_owned();
            if file.ends_with(".app") {
                let Ok(plist) = std::fs::read(path.join("Contents/Info.plist")) else { continue };
                if let Some(mut item) = bundle(&plist, &file, scope) {
                    item.installed = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs() as i64);
                    out.push(item);
                }
            } else if depth > 1 && e.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&path, depth - 1, scope, out);
            }
        }
    }

    let mut out = Vec::new();
    // /Applications/Utilities is inside /Applications (depth 2).
    walk(Path::new("/Applications"), 2, "machine", &mut out);
    if let Some(home) = std::env::var_os("HOME") {
        walk(&PathBuf::from(home).join("Applications"), 2, "user", &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_info_plist() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Safari</string>
  <key>CFBundleDisplayName</key><string>Safari Browser</string>
  <key>CFBundleShortVersionString</key><string>18.1</string>
  <key>CFBundleVersion</key><string>20619.2.8</string>
  <key>CFBundleIdentifier</key><string>com.apple.Safari</string>
</dict></plist>"#;
        let i = bundle(xml, "Safari.app", "machine").unwrap();
        assert_eq!(
            (i.name.as_str(), i.version.as_str(), i.id.as_str()),
            ("Safari Browser", "18.1", "com.apple.Safari")
        );
        assert_eq!((i.source.as_str(), i.scope.as_str(), i.user_facing), ("app", "machine", true));

        let bare = br#"<?xml version="1.0"?><plist version="1.0"><dict>
  <key>CFBundleVersion</key><string>7</string></dict></plist>"#;
        let i = bundle(bare, "Tool.app", "user").unwrap();
        assert_eq!((i.name.as_str(), i.version.as_str(), i.scope.as_str()), ("Tool", "7", "user"));
        assert!(bundle(b"garbage", "X.app", "machine").is_none());
    }
}
