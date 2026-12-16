//! macOS: the Software Update preferences its background check writes and
//! the install history (both readable by every user). Restart needed is not
//! known here ("").
//! Tried on a Mac on 2026-12-02 with no update pending (0, correct), and on
//! 2026-12-16 (Mac mini M1, macOS 26.7.4, example `diag`) with one pending
//! (1, correct) and the last install 13 h before, the 26.7.4 update of that
//! night in the install history; before, the last install was "unknown".

use nuvira_proto::v1::Updates;

const PLIST: &str = "/Library/Preferences/com.apple.SoftwareUpdate.plist";
const HISTORY: &str = "/Library/Receipts/InstallHistory.plist";

pub(super) fn read() -> Updates {
    match std::fs::read(PLIST).map_err(|e| e.to_string()).and_then(|d| super::macos_parse::parse(&d)) {
        Ok(mut u) => {
            let history = std::fs::read(HISTORY).map_or(0, |d| super::macos_parse::last_update_install(&d));
            u.last_install = u.last_install.max(history);
            u
        }
        Err(e) => Updates { error: format!("Software Update preferences: {e}"), ..Default::default() },
    }
}
