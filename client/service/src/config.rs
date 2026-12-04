//! Service configuration and paths.
//!
//! - Programs: `%ProgramFiles%\nuvira` (writable by administrators only: the
//!   service runs as SYSTEM and must not run files that users can modify).
//! - Data: `%ProgramData%\nuvira`, accessible only to SYSTEM and administrators:
//!   it holds the device key (hence the ID) and the permanent password.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const SERVICE_NAME: &str = "nuvira";
pub const SERVICE_DISPLAY_NAME: &str = "NuviraHub";
pub const SERVICE_DESCRIPTION: &str =
    "Unattended remote access with NuviraHub: starts the agent in the session of the person using the PC.";
/// The single program installed: the app, which also contains agent, viewer and
/// service (`nuvira.exe agent ...`, `nuvira.exe service run`).
pub const PROGRAM_EXE: &str = "nuvira.exe";
/// Programs of earlier installations, removed when updating.
pub const OLD_EXES: [&str; 2] = ["nuvira-agent.exe", "nuvira-service.exe"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// nuvira-server to register with (host[:port]).
    pub server: String,
    /// Server certificate fingerprint; without it, the one seen at the first connection is remembered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_key: Option<String>,
    /// Permanent password for unattended access, as a hash (`nuvira_secret`).
    /// Earlier versions stored it in clear text under "password": converted at load.
    #[serde(alias = "password")]
    pub password_hash: String,
    /// auto, udp or websocket.
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_ws: Option<String>,
    /// ProductCode of the MSI package that installed NuviraHub (Intune, GPO, RMM
    /// tools): the installed apps entry then removes it through Windows Installer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msi_product: Option<String>,
    /// Profile of a customised installer of the Pro server (see `profile`): the
    /// installation's own; the policy's is never saved here, so taking the policy
    /// away brings this one back ([`crate::policy::OnRemoval::Local`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The values the organisation's policies set at their last application
    /// ([`crate::policy::Policy::set_keys`]), to say in the log when one is taken away.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_keys: Vec<String>,
}

fn default_transport() -> String {
    "auto".into()
}

impl ServiceConfig {
    pub fn load() -> Result<Self> {
        let path = config_path();
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut config: Self =
            serde_json::from_str(&text).with_context(|| format!("{} is not valid", path.display()))?;
        if !nuvira_secret::is_hash(&config.password_hash) {
            // Written by an earlier version: from now on only the hash is kept.
            config.password_hash = nuvira_secret::hash(&config.password_hash);
            config.save()?;
        }
        Ok(config)
    }

    /// Puts the policies of the organisation (Group Policy, Intune) in place of the
    /// settings they set: only those that keep their value when the policy is taken
    /// away ([`crate::policy::OnRemoval::Keep`]: server, its key, password). The
    /// others are read from the policies where they are used. True if something
    /// changed.
    pub fn apply_policy(&mut self, policy: &crate::policy::Policy) -> bool {
        let before = (self.server.clone(), self.server_key.clone(), self.password_hash.clone());
        if let Some(server) = &policy.server
            && !server.eq_ignore_ascii_case(&self.server)
        {
            self.server = server.clone();
            // The remembered fingerprint was the old server's.
            self.server_key = None;
        }
        if let Some(key) = &policy.server_key {
            self.server_key = Some(key.clone());
        }
        if let Some(hash) = &policy.password_hash {
            self.password_hash = hash.clone();
        }
        use crate::policy::Key;
        let value = |key: Key| match key {
            Key::Server => Some(self.server.clone()),
            Key::ServerKey => self.server_key.clone(),
            Key::Profile => self.profile.clone(),
            Key::ErrorReports | Key::ErrorReportsProject => Some("the person's choice".to_string()),
            Key::PasswordHash => None,
        };
        for line in crate::policy::no_longer_set(&self.policy_keys, policy, value) {
            tracing::info!("{line}");
        }
        let keys = policy.set_keys();
        let keys_changed = keys != self.policy_keys;
        self.policy_keys = keys;
        keys_changed || before != (self.server.clone(), self.server_key.clone(), self.password_hash.clone())
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        std::fs::write(&path, serde_json::to_string_pretty(self)?)
            .with_context(|| format!("writing {}", path.display()))
    }
}

fn env_dir(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| fallback.into()).join("nuvira")
}

pub fn program_dir() -> PathBuf {
    env_dir("ProgramFiles", r"C:\Program Files")
}

pub fn data_dir() -> PathBuf {
    env_dir("ProgramData", r"C:\ProgramData")
}

pub fn config_path() -> PathBuf {
    data_dir().join("service.json")
}

/// Written by the agent as soon as it is registered on the server: "ID password".
pub fn online_path() -> PathBuf {
    data_dir().join("online")
}

pub fn identity_path() -> PathBuf {
    data_dir().join("device.key")
}

pub fn service_log() -> PathBuf {
    data_dir().join("service.log")
}

pub fn agent_log() -> PathBuf {
    data_dir().join("agent.log")
}

/// Present while the agent has a session in progress: updates wait for it to end.
pub fn busy_path() -> PathBuf {
    data_dir().join("busy")
}

/// Downloaded updates, in the protected data folder: nobody can swap them before they run.
pub fn update_dir() -> PathBuf {
    data_dir().join("update")
}

/// Copy of the program that ran well, kept by the service: an update stopped halfway
/// may lose the program in Program Files, and the rescue task puts this one back.
pub fn backup_program() -> PathBuf {
    data_dir().join("backup").join(PROGRAM_EXE)
}

pub fn update_log() -> PathBuf {
    data_dir().join("update.log")
}

/// Moves a log that is too large to `.1` (only the previous generation is kept).
pub fn rotate_log(path: &Path, max_bytes: u64) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > max_bytes) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
}

pub use crate::random_password;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Policy;

    #[test]
    fn a_policy_taken_away_keeps_its_value_and_is_remembered() {
        let mut c: ServiceConfig =
            serde_json::from_str(r#"{"server":"a.example.com","password_hash":"h"}"#).unwrap();
        assert!(c.policy_keys.is_empty());
        let policy = Policy {
            server: Some("b.example.com".into()),
            server_key: Some("bb".into()),
            ..Default::default()
        };
        assert!(c.apply_policy(&policy));
        assert_eq!(c.policy_keys, ["Server", "ServerKey"]);
        // The same policies again: nothing to save.
        assert!(!c.apply_policy(&policy));
        // ServerKey taken away: the value stays, the change of the keys is saved.
        assert!(c.apply_policy(&Policy { server_key: None, ..policy.clone() }));
        assert_eq!((c.server.as_str(), c.server_key.as_deref()), ("b.example.com", Some("bb")));
        assert_eq!(c.policy_keys, ["Server"]);
        let text = serde_json::to_string(&c).unwrap();
        assert!(text.contains(r#""policy_keys":["Server"]"#), "{text}");
        // The profile's policy never touches the installation's own profile.
        c.profile = Some("local".into());
        assert!(c.apply_policy(&Policy { profile: Some("gpo".into()), ..policy.clone() }));
        assert_eq!(c.profile.as_deref(), Some("local"));
        assert!(c.apply_policy(&policy));
        assert_eq!(c.profile.as_deref(), Some("local"));
        // All taken away: nothing remembered, nothing written.
        assert!(c.apply_policy(&Policy::default()));
        assert_eq!(c.server, "b.example.com");
        assert!(!serde_json::to_string(&c).unwrap().contains("policy_keys"));
    }
}
