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

/// The largest file of a user read by root (a unit is a few hundred bytes).
pub(crate) const USER_FILE_MAX: u64 = 64 * 1024;

/// A file in a folder of a user, read as root: only if it is a regular file (not a
/// link, a FIFO that would hang the service, a device such as /dev/zero) of at most
/// [`USER_FILE_MAX`] bytes.
pub(crate) fn read_user_file(path: &Path) -> Option<String> {
    read_user_file_with_meta(path).map(|(text, _)| text)
}

/// [`read_user_file`], with the file's metadata (its owner, when it was written).
pub(crate) fn read_user_file_with_meta(path: &Path) -> Option<(String, std::fs::Metadata)> {
    let (bytes, meta) = read_user_bytes(path)?;
    Some((String::from_utf8(bytes).ok()?, meta))
}

fn read_user_bytes(path: &Path) -> Option<(Vec<u8>, std::fs::Metadata)> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    // O_NONBLOCK: opening a FIFO does not wait for a writer.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > USER_FILE_MAX {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(USER_FILE_MAX).read_to_end(&mut bytes).ok()?;
    Some((bytes, meta))
}

/// The person's copy of the key in `copy` (their file, read by root as
/// [`read_user_file`]) is still a handed-over copy of the computer's `key`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn is_handed_copy(copy: &Path, key: &Path) -> bool {
    let copy = read_user_bytes(copy)
        .and_then(|(bytes, _)| nuvira_transport::identity::public_key_of_handed(&bytes));
    copy.is_some() && copy == nuvira_transport::identity::public_key_of(key)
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

    /// The files the person's agent has (theirs to change): a FIFO in place of one is
    /// refused at once, never waited on.
    #[test]
    fn the_persons_copy_never_hangs_root() {
        let dir = std::env::temp_dir().join(format!("nuvira-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (key, copy) = (dir.join("key"), dir.join("copy"));
        nuvira_transport::identity::Identity::load_or_create(&key).unwrap();
        nuvira_transport::identity::hand_over(&key, &copy).unwrap();
        assert!(is_handed_copy(&copy, &key));
        assert!(!is_handed_copy(&key, &key), "not a handed-over copy");
        assert!(!is_handed_copy(&dir.join("missing"), &key));
        let fifo = dir.join("fifo");
        let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid, NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let started = std::time::Instant::now();
        assert!(!is_handed_copy(&fifo, &key));
        assert_eq!(read_user_file(&fifo), None);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
