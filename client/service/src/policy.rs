//! Settings an administrator sets for the computers of an organisation. They win
//! over the settings of the service and of the app.
//!
//! - Windows: Group Policy or Intune (the NuviraHub ADMX template,
//!   deploy/windows/policy), values under `HKLM\SOFTWARE\Policies\nuvira`,
//!   readable by every user, writable only by administrators and by the system
//!   applying the policies.
//! - Linux: `/etc/nuvira/policy.json`, put there by the organisation's tools
//!   (Ansible, Puppet, Salt, Landscape…): `{"server": …, "server_key": …,
//!   "password_hash": …, "profile": …}`. Only a file of root's that nobody else can
//!   change counts.
//! - macOS: preferences of `io.github.nuvira-hub.nuvira` for the whole Mac, from a
//!   configuration profile of an MDM (`/Library/Managed Preferences`) or, without
//!   one, written by an administrator (`sudo defaults write
//!   /Library/Preferences/io.github.nuvira-hub.nuvira Server …`): keys `Server`,
//!   `ServerKey`, `PasswordHash`, `Profile`, as the Windows policies, and
//!   `Keyboard` (`auto`, `iso` or `ansi`, macOS only: see [`Policy::keyboard`]).
//! - Error reports, everywhere: `ErrorReports` and `ErrorReportsProject` (Linux
//!   `error_reports`, `error_reports_project`): `on`, `off` or `user` (the person
//!   decides). Read by every program through `nuvira_reports::consent`.
//!
//! When the administrator takes a policy away ([`OnRemoval`]):
//!
//! - `Server` (with `ServerKey`, always as a pair) and `PasswordHash` keep their
//!   last value on the computer: they are written over the local settings, so the
//!   computer stays reachable by the technicians. To change them, set a new value.
//! - Every other policy (`Profile`, macOS `Keyboard`, `NoTray`, `ErrorReports`,
//!   `ErrorReportsProject`, and those to come) works as a
//!   classic Group Policy: its value is never written over the local setting, the
//!   setting in force is [`in_force`] (the policy's, otherwise the local one), so
//!   taking the policy away brings back the local setting.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    /// NuviraHub server (host[:port]).
    pub server: Option<String>,
    /// Its certificate fingerprint.
    pub server_key: Option<String>,
    /// Permanent password for unattended access, as a hash (`nuvira service password-hash`):
    /// the policies are readable by every user, so never the password itself.
    pub password_hash: Option<String>,
    /// Profile of a customised installer of the Pro server (logo, colours, contacts).
    pub profile: Option<String>,
    /// macOS: the kind of keyboard of the Mac, `iso` or `ansi` (`auto` or not set:
    /// what macOS reports). A Mac without a keyboard of its own (Mac mini, Mac
    /// Studio in a rack) reports ANSI, and on an ISO layout (Italian, German,
    /// French…) the key left of 1 and the one left of Z then come out swapped.
    /// Given to the agent as `NUVIRA_MAC_KEYBOARD`. Never saved
    /// ([`OnRemoval::Local`]): taken away, the agent goes back to the local setting
    /// (its own `NUVIRA_MAC_KEYBOARD`, otherwise what macOS reports).
    pub keyboard: Option<String>,
    /// No icon of the app in the notification area / menu bar / top bar (the app's
    /// tray icon): during a session it is shown anyway. Windows: DWORD `NoTray` = 1;
    /// Linux: `"no_tray": true`; macOS: `NoTray` true.
    pub no_tray: bool,
    /// Error reports of this computer's programs: `on` (sent to its server), `off`
    /// (never sent); not set or `user`: the person decides in the app. Windows:
    /// `ErrorReports` (text `on`/`off`/`user`, or DWORD 1/0); Linux:
    /// `"error_reports": "on"`; macOS: `ErrorReports`. Never saved
    /// ([`OnRemoval::Local`]).
    pub error_reports: Option<String>,
    /// The same for the copy to the NuviraHub developers (`ErrorReportsProject`,
    /// `error_reports_project`): `on` sends it even if the person did not agree.
    pub error_reports_project: Option<String>,
}

impl Policy {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The same for the service and its agent: `no_tray` concerns only the app, and
    /// the error reports' rules are read by every program when it sends, so
    /// changing them does not start the service again.
    pub fn same_for_service(&self, other: &Policy) -> bool {
        let common = |p: &Policy| Policy {
            no_tray: false,
            error_reports: None,
            error_reports_project: None,
            ..p.clone()
        };
        common(self) == common(other)
    }

    /// The error reports' rules of these policies.
    pub fn error_rules(&self) -> nuvira_reports::Rules {
        let rule = |v: &Option<String>| {
            v.as_deref().and_then(nuvira_reports::Rule::parse).unwrap_or(nuvira_reports::Rule::User)
        };
        nuvira_reports::Rules { send: rule(&self.error_reports), project: rule(&self.error_reports_project) }
    }

    /// Empty values count as not set; a password that is not a usable hash (a
    /// password in clear text, a hash cut short or with other parameters) is
    /// ignored, and said once in the log.
    fn cleaned(self) -> Self {
        let set = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        Self {
            server: set(self.server),
            server_key: set(self.server_key),
            password_hash: set(self.password_hash).filter(|h| usable_hash(h)),
            profile: set(self.profile),
            keyboard: set(self.keyboard)
                .map(|k| k.to_ascii_lowercase())
                .filter(|k| matches!(k.as_str(), "iso" | "ansi")),
            no_tray: self.no_tray,
            error_reports: error_rule(self.error_reports),
            error_reports_project: error_rule(self.error_reports_project),
        }
    }
}

/// `on` or `off`; `user`, empty or not understood: not set (the person decides),
/// the last said once in the log.
fn error_rule(value: Option<String>) -> Option<String> {
    let value = value?;
    match nuvira_reports::Rule::parse(&value) {
        Some(nuvira_reports::Rule::User) => None,
        Some(rule) => Some(rule.name().to_string()),
        None => {
            tracing::warn!("error reports' policy {value:?} ignored: on, off or user");
            None
        }
    }
}

/// A setting the policies can set, by the name the administrator writes: the key of
/// `policy.json` on Linux, the value under `HKLM\SOFTWARE\Policies\nuvira` on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Server,
    ServerKey,
    PasswordHash,
    Profile,
    ErrorReports,
    ErrorReportsProject,
}

/// What a setting does when its policy is taken away (see the module's notes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnRemoval {
    /// The last value stays on the computer: without it the computer would no
    /// longer be reachable (server and its key, permanent password).
    Keep,
    /// Back to the local setting, as a Group Policy: the policy's value is never
    /// saved over the local one.
    Local,
}

/// A setting of the [`OnRemoval::Local`] kind in force: the policy's value while the
/// policy is set, otherwise the local one.
pub fn in_force<T: Clone>(policy: &Option<T>, local: &Option<T>) -> Option<T> {
    policy.clone().or_else(|| local.clone())
}

impl Key {
    const ALL: [Key; 6] = [
        Key::Server,
        Key::ServerKey,
        Key::PasswordHash,
        Key::Profile,
        Key::ErrorReports,
        Key::ErrorReportsProject,
    ];

    pub fn on_removal(self) -> OnRemoval {
        match self {
            Key::Server | Key::ServerKey | Key::PasswordHash => OnRemoval::Keep,
            Key::Profile | Key::ErrorReports | Key::ErrorReportsProject => OnRemoval::Local,
        }
    }

    pub fn name(self) -> &'static str {
        match (self, cfg!(windows)) {
            (Key::Server, false) => "server",
            (Key::ServerKey, false) => "server_key",
            (Key::PasswordHash, false) => "password_hash",
            (Key::Profile, false) => "profile",
            (Key::ErrorReports, false) => "error_reports",
            (Key::ErrorReportsProject, false) => "error_reports_project",
            (Key::Server, true) => "Server",
            (Key::ServerKey, true) => "ServerKey",
            (Key::PasswordHash, true) => "PasswordHash",
            (Key::Profile, true) => "Profile",
            (Key::ErrorReports, true) => "ErrorReports",
            (Key::ErrorReportsProject, true) => "ErrorReportsProject",
        }
    }
}

impl Policy {
    /// The names ([`Key::name`]) of the keys set, remembered with the settings to
    /// tell when one is taken away.
    pub fn set_keys(&self) -> Vec<String> {
        Key::ALL
            .into_iter()
            .filter(|k| match k {
                Key::Server => self.server.is_some(),
                Key::ServerKey => self.server_key.is_some(),
                Key::PasswordHash => self.password_hash.is_some(),
                Key::Profile => self.profile.is_some(),
                Key::ErrorReports => self.error_reports.is_some(),
                Key::ErrorReportsProject => self.error_reports_project.is_some(),
            })
            .map(|k| k.name().to_string())
            .collect()
    }
}

/// The log's lines for the keys `previous` (the [`Policy::set_keys`] of the last
/// application) has and the policies set no longer. A key of the
/// [`OnRemoval::Keep`] kind leaves its value in place (documented in
/// `docs/30-msi-deployment.md`, `34-linux-deployment.md`, `35-macos-deployment.md`),
/// e.g. "no longer set by the policies: keeping server=nuvira.example.com"; one of
/// the [`OnRemoval::Local`] kind goes back to the local setting, e.g. "no longer set
/// by the policies: back to the local setting profile=(none)". `value` is the value
/// now in force for a key (for a `Local` key: the local one); the password's hash
/// is never written.
pub fn no_longer_set(
    previous: &[String],
    policy: &Policy,
    value: impl Fn(Key) -> Option<String>,
) -> Vec<String> {
    let now = policy.set_keys();
    Key::ALL
        .into_iter()
        .filter(|k| previous.iter().any(|p| p == k.name()) && !now.iter().any(|n| n == k.name()))
        .map(|k| {
            let shown = match k {
                Key::PasswordHash => "(the hash in place, not shown)".to_string(),
                _ => value(k).unwrap_or_else(|| "(none)".to_string()),
            };
            let what = match k.on_removal() {
                OnRemoval::Keep => "keeping",
                OnRemoval::Local => "back to the local setting",
            };
            format!("no longer set by the policies: {what} {}={shown}", k.name())
        })
        .collect()
}

/// A policy's password hash [`nuvira_secret::verify`] can match. Not one: a
/// warning, once per program run (the policies are read often).
fn usable_hash(hash: &str) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    let usable = nuvira_secret::is_valid_hash(hash);
    if !usable && !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "the policy's password hash is ignored: it is not a hash made by \
             `nuvira service password-hash` (a password in clear text, or a hash cut short?)"
        );
    }
    usable
}

/// The policies in place.
#[cfg(windows)]
pub fn read() -> Policy {
    Policy {
        server: windows_value("Server"),
        server_key: windows_value("ServerKey"),
        password_hash: windows_value("PasswordHash"),
        profile: windows_value("Profile"),
        keyboard: None,
        no_tray: windows_flag("NoTray"),
        error_reports: windows_value("ErrorReports").or_else(|| windows_dword("ErrorReports").map(on_off)),
        error_reports_project: windows_value("ErrorReportsProject")
            .or_else(|| windows_dword("ErrorReportsProject").map(on_off)),
    }
    .cleaned()
}

#[cfg(windows)]
fn on_off(value: u32) -> String {
    if value != 0 { "on" } else { "off" }.to_string()
}

/// A DWORD policy set to something other than 0.
#[cfg(windows)]
fn windows_flag(name: &str) -> bool {
    windows_dword(name).is_some_and(|v| v != 0)
}

/// A DWORD policy, if set.
#[cfg(windows)]
fn windows_dword(name: &str) -> Option<u32> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::{HSTRING, w};

    let mut value = 0u32;
    let mut len = 4u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\Policies\\nuvira"),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut len),
        )
    }
    .ok()
    .ok()
    .map(|_| value)
}

#[cfg(windows)]
fn windows_value(name: &str) -> Option<String> {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::{HSTRING, w};

    let name = HSTRING::from(name);
    let mut len = 0u32;
    let key = w!("SOFTWARE\\Policies\\nuvira");
    unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key, &name, RRF_RT_REG_SZ, None, None, Some(&mut len)) }
        .ok()
        .ok()?;
    let mut buf = vec![0u16; (len as usize).div_ceil(2)];
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            &name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut len),
        )
    }
    .ok()
    .ok()?;
    let text = String::from_utf16_lossy(&buf[..(len as usize / 2).min(buf.len())]);
    Some(text.trim_end_matches('\0').to_string())
}

/// The file of the policies on Linux.
#[cfg(target_os = "linux")]
pub const POLICY_FILE: &str = "/etc/nuvira/policy.json";

/// The policies in place.
#[cfg(target_os = "linux")]
pub fn read() -> Policy {
    read_file(std::path::Path::new(POLICY_FILE))
}

#[cfg(target_os = "linux")]
fn read_file(path: &std::path::Path) -> Policy {
    #[derive(serde::Deserialize)]
    struct File {
        server: Option<String>,
        server_key: Option<String>,
        password_hash: Option<String>,
        profile: Option<String>,
        #[serde(default)]
        no_tray: bool,
        #[serde(default)]
        error_reports: Option<serde_json::Value>,
        #[serde(default)]
        error_reports_project: Option<serde_json::Value>,
    }
    if !root_only(path) {
        return Policy::default();
    }
    let Ok(text) = std::fs::read_to_string(path) else { return Policy::default() };
    match serde_json::from_str::<File>(&text) {
        Ok(f) => Policy {
            server: f.server,
            server_key: f.server_key,
            password_hash: f.password_hash,
            profile: f.profile,
            keyboard: None,
            no_tray: f.no_tray,
            error_reports: f.error_reports.as_ref().and_then(rule_text),
            error_reports_project: f.error_reports_project.as_ref().and_then(rule_text),
        }
        .cleaned(),
        Err(e) => {
            tracing::warn!("{} ignored: {e}", path.display());
            Policy::default()
        }
    }
}

/// The file and its folders belong to root and nobody else can write them
/// (otherwise any user could choose the server and the password).
#[cfg(unix)]
fn root_only(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !path.exists() {
        return false;
    }
    let mut current = Some(path);
    while let Some(p) = current {
        match std::fs::metadata(p) {
            Ok(m) if m.uid() == 0 && m.mode() & 0o022 == 0 => {}
            Ok(_) => {
                if cfg!(not(test)) {
                    tracing::warn!("{} ignored: it must belong to root and be writable by root only", path.display());
                }
                return false;
            }
            Err(_) => return false,
        }
        current = p.parent().filter(|p| !p.as_os_str().is_empty());
    }
    true
}

/// The profile's preferences on macOS (the MDM's win over the administrator's).
#[cfg(target_os = "macos")]
pub const MANAGED_PREFERENCES: &str = "/Library/Managed Preferences/io.github.nuvira-hub.nuvira.plist";
#[cfg(target_os = "macos")]
pub const LOCAL_PREFERENCES: &str = "/Library/Preferences/io.github.nuvira-hub.nuvira.plist";

/// The policies in place.
#[cfg(target_os = "macos")]
pub fn read() -> Policy {
    let managed = read_plist(std::path::Path::new(MANAGED_PREFERENCES));
    let local = read_plist(std::path::Path::new(LOCAL_PREFERENCES));
    Policy {
        server: managed.server.or(local.server),
        server_key: managed.server_key.or(local.server_key),
        password_hash: managed.password_hash.or(local.password_hash),
        profile: managed.profile.or(local.profile),
        keyboard: managed.keyboard.or(local.keyboard),
        no_tray: managed.no_tray || local.no_tray,
        error_reports: managed.error_reports.or(local.error_reports),
        error_reports_project: managed.error_reports_project.or(local.error_reports_project),
    }
}

/// A property list (binary or XML) through `plutil`, which turns it into JSON.
#[cfg(target_os = "macos")]
fn read_plist(path: &std::path::Path) -> Policy {
    if !root_only(path) {
        return Policy::default();
    }
    let Ok(out) = std::process::Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-"]).arg(path).output()
    else {
        return Policy::default();
    };
    if !out.status.success() {
        tracing::warn!("{} ignored: {}", path.display(), String::from_utf8_lossy(&out.stderr).trim());
        return Policy::default();
    }
    from_keys(&serde_json::from_slice(&out.stdout).unwrap_or_default())
}

/// The keys of the Windows policies (and of the macOS profile).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn from_keys(value: &serde_json::Value) -> Policy {
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    Policy {
        server: text("Server"),
        server_key: text("ServerKey"),
        password_hash: text("PasswordHash"),
        profile: text("Profile"),
        keyboard: text("Keyboard"),
        no_tray: value.get("NoTray").and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0))).unwrap_or(false),
        error_reports: value.get("ErrorReports").and_then(rule_text),
        error_reports_project: value.get("ErrorReportsProject").and_then(rule_text),
    }
    .cleaned()
}

/// A rule as written in a JSON file or a profile: text, boolean or number.
#[cfg_attr(windows, allow(dead_code))]
fn rule_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Bool(b) => Some(if *b { "on" } else { "off" }.to_string()),
        serde_json::Value::Number(n) => Some(if n.as_i64() != Some(0) { "on" } else { "off" }.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_of_the_profile() {
        let value = serde_json::json!({"Server": "nuvira.example.com", "ServerKey": "", "Other": 1});
        let p = from_keys(&value);
        assert_eq!(p.server.as_deref(), Some("nuvira.example.com"));
        assert_eq!(p.server_key, None);
    }

    #[test]
    fn no_tray_does_not_restart_the_service() {
        let a = Policy { server: Some("a.example.com".into()), ..Default::default() };
        assert!(a.same_for_service(&Policy { no_tray: true, ..a.clone() }));
        assert!(!a.same_for_service(&Policy { server: Some("b.example.com".into()), ..a.clone() }));
    }

    #[test]
    fn error_reports_keys() {
        let p = from_keys(&serde_json::json!({ "ErrorReports": "ON", "ErrorReportsProject": false }));
        assert_eq!(p.error_reports.as_deref(), Some("on"));
        assert_eq!(p.error_reports_project.as_deref(), Some("off"));
        let rules = p.error_rules();
        assert_eq!((rules.send, rules.project), (nuvira_reports::Rule::On, nuvira_reports::Rule::Off));
        // "user", or not understood: not set, the person decides.
        let p = from_keys(&serde_json::json!({ "ErrorReports": "user", "ErrorReportsProject": "maybe" }));
        assert_eq!((p.error_reports.as_deref(), p.error_reports_project.as_deref()), (None, None));
        assert_eq!(p.error_rules(), nuvira_reports::Rules::default());
        assert!(from_keys(&serde_json::json!({ "ErrorReports": 1 })).error_reports.as_deref() == Some("on"));
        // Not a reason to start the service again.
        let a = Policy::default();
        assert!(a.same_for_service(&Policy { error_reports: Some("on".into()), ..Default::default() }));
        // Taken away: back to the person's choice, never kept.
        assert_eq!(Key::ErrorReports.on_removal(), OnRemoval::Local);
        assert_eq!(Key::ErrorReportsProject.on_removal(), OnRemoval::Local);
    }

    #[test]
    fn no_tray_key() {
        assert!(from_keys(&serde_json::json!({ "NoTray": true })).no_tray);
        assert!(from_keys(&serde_json::json!({ "NoTray": 1 })).no_tray);
        assert!(!from_keys(&serde_json::json!({ "NoTray": false })).no_tray);
        assert!(!from_keys(&serde_json::json!({})).no_tray);
    }

    #[test]
    fn keyboard_kind() {
        let kind = |v: &str| from_keys(&serde_json::json!({ "Keyboard": v })).keyboard;
        assert_eq!(kind("ISO").as_deref(), Some("iso"));
        assert_eq!(kind(" ansi ").as_deref(), Some("ansi"));
        assert_eq!(kind("auto"), None);
        assert_eq!(kind("jis"), None);
    }

    #[test]
    fn empty_values_are_not_set() {
        let p = Policy { server: Some("  ".into()), password_hash: Some("clear text".into()), ..Default::default() };
        assert!(p.cleaned().is_empty());
        let p = Policy { server: Some(" nuvira.example.com ".into()), ..Default::default() };
        assert_eq!(p.cleaned().server.as_deref(), Some("nuvira.example.com"));
    }

    #[test]
    fn a_key_taken_away_is_said() {
        let hash = nuvira_secret::hash("long enough");
        let all = Policy {
            server: Some("a.example.com".into()),
            server_key: Some("aa".into()),
            password_hash: Some(hash.clone()),
            profile: Some("p1".into()),
            keyboard: None,
            no_tray: false,
            error_reports: Some("off".into()),
            error_reports_project: Some("on".into()),
        };
        let name = |k: Key| k.name().to_string();
        assert_eq!(all.set_keys(), Key::ALL.map(name).to_vec());
        let kept = |k: Key| match k {
            Key::Server => Some("a.example.com".to_string()),
            Key::Profile => Some("p1".to_string()),
            Key::ErrorReports | Key::ErrorReportsProject => Some("the person's choice".to_string()),
            _ => None,
        };
        // Nothing remembered yet (the first start of a version that remembers): silent.
        assert!(no_longer_set(&[], &Policy::default(), kept).is_empty());
        // The same keys: silent.
        assert!(no_longer_set(&all.set_keys(), &all, kept).is_empty());
        // Two taken away.
        let fewer = Policy { server: None, password_hash: None, ..all.clone() };
        let lines = no_longer_set(&all.set_keys(), &fewer, kept);
        let (server, hash_key) = (Key::Server.name(), Key::PasswordHash.name());
        assert_eq!(
            lines,
            [
                format!("no longer set by the policies: keeping {server}=a.example.com"),
                format!("no longer set by the policies: keeping {hash_key}=(the hash in place, not shown)"),
            ]
        );
        assert!(!lines.concat().contains(&hash));
        // All taken away (the file deleted); a value not there is said so.
        let lines = no_longer_set(&all.set_keys(), &Policy::default(), kept);
        assert_eq!(lines.len(), 6);
        assert_eq!(
            lines[4],
            format!(
                "no longer set by the policies: back to the local setting {}=the person's choice",
                Key::ErrorReports.name()
            )
        );
        assert!(lines[1].ends_with(&format!("{}=(none)", Key::ServerKey.name())), "{lines:?}");
        assert_eq!(
            lines[3],
            format!("no longer set by the policies: back to the local setting {}=p1", Key::Profile.name())
        );
        // A key added is not "taken away".
        assert!(no_longer_set(&fewer.set_keys(), &all, kept).is_empty());
    }

    #[test]
    fn what_a_removal_does() {
        // Without these the computer would be lost to the technicians.
        for key in [Key::Server, Key::ServerKey, Key::PasswordHash] {
            assert_eq!(key.on_removal(), OnRemoval::Keep, "{key:?}");
        }
        assert_eq!(Key::Profile.on_removal(), OnRemoval::Local);
        let (set, local) = (Some("policy".to_string()), Some("local".to_string()));
        assert_eq!(in_force(&set, &local), set);
        assert_eq!(in_force(&None, &local), local);
        assert_eq!(in_force::<String>(&None, &None), None);
    }

    /// APP-7: only a hash `verify` can match is taken from the policies.
    #[test]
    fn only_usable_hashes() {
        let with =
            |h: &str| Policy { password_hash: Some(h.into()), ..Default::default() }.cleaned().password_hash;
        let good = nuvira_secret::hash("long enough");
        assert_eq!(with(&format!(" {good} ")).as_deref(), Some(good.as_str()));
        // Cut short in a copy and paste, or with one iteration.
        assert_eq!(with(&good[..good.len() - 2]), None);
        assert_eq!(with("pbkdf2-sha256$1$0707070707070707070707070707070707$00"), None);
        assert_eq!(with("long enough"), None);
    }
}
