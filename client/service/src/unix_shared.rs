//! What the user services of Linux (systemd) and macOS (launchd) share: the
//! states shown by the app, the install options and the permanent password,
//! kept as a hash in `service.env` (mode 0600) in the user's data folder.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The same states as the Windows service, for the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    Running,
    Changing,
}

pub struct InstallOptions {
    pub server: String,
    pub server_key: Option<String>,
    /// `None`: the current one is kept, or one is generated the first time.
    pub password: Option<String>,
}

/// What `nuvira service deploy` did.
#[derive(Debug)]
pub struct Deployed {
    /// The permanent password, when one was made: shown once.
    pub generated: Option<String>,
    /// The server the computer was installed with (empty: the public one).
    pub server: String,
}

pub(crate) fn home() -> Result<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).context("HOME not set")
}

pub(crate) fn env_path() -> PathBuf {
    nuvira_transport::identity::data_dir().join("service.env")
}

const HASH_VAR: &str = "NUVIRA_PASSWORD_HASH=";

/// Saves the permanent password chosen in `opts`, keeps the current one, or
/// generates one the first time. Returns it when generated, to show it once.
pub(crate) fn store_password(opts: &InstallOptions) -> Result<Option<String>> {
    let store = |password: &str| {
        write_private(&env_path(), &format!("{HASH_VAR}{}\n", nuvira_secret::hash(password)))
    };
    Ok(match (&opts.password, env_path().exists()) {
        (Some(password), _) => {
            store(password)?;
            None
        }
        (None, true) => None,
        (None, false) => {
            let password = crate::random_password();
            store(&password)?;
            Some(password)
        }
    })
}

/// The hash saved by [`store_password`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn password_hash() -> Result<String> {
    let text = std::fs::read_to_string(env_path()).context("service.env")?;
    text.lines()
        .find_map(|l| l.strip_prefix(HASH_VAR))
        .map(|h| h.trim().to_string())
        .context("no password in service.env")
}

/// The service runs this same program: there is never an older installed one.
pub fn installed_version() -> Option<String> {
    None
}

pub(crate) fn write_private(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file =
        std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(text.as_bytes())?;
    // An existing file keeps its mode with `mode()`: set it again.
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

/// The crash files of the computer's root parts (`<system>/crashes`, see
/// `system_data_dir`) not handed over yet, copied into `<session>/crashes` for the
/// agent of the person in front, which sends them to the server (the daemon has
/// no connection of its own). Called while `session` is still root's and new
/// (before it is given to the person), so nothing can be swapped in its place;
/// each file is handed once (a marker in `<system>/crashes/sent`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn hand_crash_files(system: &Path, session: &Path, uid: u32, gid: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let from = system.join("crashes");
    let Ok(entries) = std::fs::read_dir(&from) else { return Ok(()) };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|n| n.starts_with("crash-") && n.ends_with(".txt"))
        .filter(|n| !from.join("sent").join(format!("{n}.handed")).exists())
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    names.sort();
    let to = session.join("crashes");
    std::fs::create_dir(&to).context("crashes")?;
    std::fs::create_dir_all(from.join("sent"))?;
    for name in &names {
        std::fs::copy(from.join(name), to.join(name)).with_context(|| name.clone())?;
        std::os::unix::fs::chown(to.join(name), Some(uid), Some(gid))?;
        std::fs::set_permissions(to.join(name), std::fs::Permissions::from_mode(0o600))?;
        std::fs::write(from.join("sent").join(format!("{name}.handed")), b"")?;
    }
    std::os::unix::fs::chown(&to, Some(uid), Some(gid))?;
    std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o700))?;
    tracing::info!(count = names.len(), "crash files of the computer's service handed to the person's agent, to be sent");
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod hand_crash_tests {
    use super::*;

    /// Each crash file goes once, into the session folder, the person's.
    #[test]
    fn crash_files_are_handed_once() {
        let base = std::env::temp_dir().join(format!("nuvira-hand-{}", std::process::id()));
        let (system, session) = (base.join("system"), base.join("session"));
        std::fs::create_dir_all(system.join("crashes")).unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(system.join("crashes").join("crash-1-service-9.txt"), b"x").unwrap();
        std::fs::write(system.join("crashes").join("notes.txt"), b"y").unwrap();
        // SAFETY: no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        hand_crash_files(&system, &session, uid, gid).unwrap();
        assert!(session.join("crashes").join("crash-1-service-9.txt").is_file());
        assert!(!session.join("crashes").join("notes.txt").exists());
        std::fs::remove_dir_all(session.join("crashes")).unwrap();
        hand_crash_files(&system, &session, uid, gid).unwrap();
        assert!(!session.join("crashes").exists(), "handed only once");
        let _ = std::fs::remove_dir_all(&base);
    }
}
