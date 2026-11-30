//! macOS: the Software Update preferences its background check writes
//! (readable by every user). Restart needed is not known here ("").
//! NOT TRIED on a Mac yet.

use nuvira_proto::v1::Updates;

const PLIST: &str = "/Library/Preferences/com.apple.SoftwareUpdate.plist";

pub(super) fn read() -> Updates {
    match std::fs::read(PLIST).map_err(|e| e.to_string()).and_then(|d| super::macos_parse::parse(&d)) {
        Ok(u) => u,
        Err(e) => Updates { error: format!("Software Update preferences: {e}"), ..Default::default() },
    }
}
