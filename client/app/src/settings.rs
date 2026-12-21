//! The settings file (`app.json` in the data folder) and where the server comes
//! from besides it: the program's file name, the customisation and the
//! organisation's policies. The `Settings` struct itself (the file's format) is
//! in main.rs.

use std::path::PathBuf;

use tracing::{info, warn};

use crate::{Settings, branding, invite, local_book};

/// Server written in the program's file name, e.g. `nuvira-host=nuvira.example.com.exe`
/// or `nuvira-host=example.com,port=21117,key=<fingerprint>.exe`: whoever hosts a
/// server hands out the same program, renamed, and it connects there with no setup.
/// Windows does not allow `:` in file names, hence `port=`. A copy saved twice by a
/// browser (`... (1).exe`) still works.
#[derive(Debug, Default, PartialEq)]
struct FileConfig {
    server: Option<String>,
    server_key: Option<String>,
    /// An invitation's code (`invite=`, the program downloaded from its page).
    invite: Option<String>,
}

fn file_config(file_name: &str) -> FileConfig {
    let stem = file_name.strip_suffix(".exe").or_else(|| file_name.strip_suffix(".EXE")).unwrap_or(file_name);
    // " (1)" added by browsers to a repeated download.
    let stem = match stem.rsplit_once(" (") {
        Some((head, tail))
            if tail.strip_suffix(')').is_some_and(|n| n.chars().all(|c| c.is_ascii_digit())) =>
        {
            head
        }
        _ => stem,
    };
    let Some((_, options)) = stem.split_once('-') else { return FileConfig::default() };
    let (mut host, mut port, mut key, mut invite) = (None, None, None, None);
    for option in options.split(',') {
        match option.trim().split_once('=') {
            Some(("host", v)) if !v.is_empty() => host = Some(v.to_string()),
            Some(("port", v)) if v.parse::<u16>().is_ok() => port = Some(v.to_string()),
            Some(("key", v)) if nuvira_transport::parse_fingerprint(v).is_ok() => key = Some(v.to_string()),
            Some(("invite", v)) if invite::valid_code(&invite::normalize(v)) => {
                invite = Some(invite::normalize(v))
            }
            _ => {}
        }
    }
    let Some(host) = host else { return FileConfig::default() };
    FileConfig {
        server: Some(match port {
            Some(port) => format!("{host}:{port}"),
            None => host,
        }),
        server_key: key,
        invite,
    }
}

/// Server and language of a customised program (they win over the file name).
pub(crate) fn apply_branding(settings: &mut Settings) {
    let Some(b) = branding::get() else { return };
    let mut changed = false;
    if !b.server.is_empty() && settings.server != b.server {
        info!("server from the customisation: {}", b.server);
        settings.token = None;
        settings.server = b.server.clone();
        settings.server_key = (!b.server_key.is_empty()).then(|| b.server_key.clone());
        changed = true;
    }
    if !b.language.is_empty()
        && (b.lock_language || settings.language.is_none())
        && settings.language.as_deref() != Some(&b.language)
    {
        settings.language = Some(b.language.clone());
        changed = true;
    }
    if changed && let Err(e) = save_settings(settings) {
        tracing::warn!("settings not saved: {e:#}");
    }
}

/// Server set by the organisation's policies (Group Policy, Intune; on Linux
/// /etc/nuvira/policy.json or the installation for the whole computer), with its
/// fingerprint.
pub(crate) fn policy_server() -> Option<(String, Option<String>)> {
    #[cfg(any(windows, unix))]
    {
        let policy = nuvira_service::policy::read();
        if let Some(server) = policy.server {
            return Some((server, policy.server_key));
        }
    }
    #[cfg(unix)]
    if let Some(state) = nuvira_service::managed::state() {
        return Some((state.server, state.server_key));
    }
    None
}

/// The organisation's policies win over the settings and the customisation: the
/// service applies them too (see nuvira_service::policy).
pub(crate) fn apply_policy(settings: &mut Settings) {
    let Some((server, key)) = policy_server() else { return };
    if settings.server.eq_ignore_ascii_case(&server) && (key.is_none() || settings.server_key == key) {
        return;
    }
    info!("server from the organisation's policies: {server}");
    if !settings.server.eq_ignore_ascii_case(&server) {
        settings.token = None;
    }
    settings.server = server;
    settings.server_key = key;
    if let Err(e) = save_settings(settings) {
        tracing::warn!("settings not saved: {e:#}");
    }
}

/// The fingerprint of `server` to give the service when it is installed or moved:
/// `configured` (the settings' own, from the file name, the customisation or the
/// policies, when they are about this server), else the one this app pinned at its
/// first connection to it (`servers.txt`). The settings often have none (a server
/// typed in by hand, or kept from the service's): reinstalling unattended access
/// then wrote the service without its server's key (Linux unit without
/// `--server-key`, 2026-12-21), and a Windows service, whose data folder has no
/// pins of its own, would have taken whatever answered first. None for the public
/// server: its fingerprint is built in.
pub(crate) fn service_server_key(server: &str, configured: Option<&str>) -> Option<String> {
    use nuvira_transport::signal::known_server;
    pick_service_key(server, configured, |s| {
        known_server::get(s).map(|fp| nuvira_transport::fingerprint_hex(&fp))
    })
}

fn pick_service_key(
    server: &str,
    configured: Option<&str>,
    pinned: impl FnOnce(&str) -> Option<String>,
) -> Option<String> {
    use nuvira_transport::signal::{PUBLIC_SERVER, known_server, server_or_public};
    if let Some(key) = configured.filter(|k| nuvira_transport::parse_fingerprint(k).is_ok()) {
        return Some(key.to_string());
    }
    let server = server_or_public(server);
    if known_server::key(server) == known_server::key(PUBLIC_SERVER) {
        return None;
    }
    pinned(server)
}

/// Applies the server in the file name, if any, to the saved settings.
pub(crate) fn apply_file_config(settings: &mut Settings) {
    let name =
        std::env::current_exe().ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    let FileConfig { server: Some(server), server_key, .. } = file_config(&name.unwrap_or_default()) else {
        return;
    };
    if settings.server == server && settings.server_key == server_key {
        return;
    }
    info!("server from the file name: {server}");
    if settings.server != server {
        // The address book sign-in applies to the server it was made on.
        settings.token = None;
    }
    settings.server = server;
    settings.server_key = server_key;
    if let Err(e) = save_settings(settings) {
        tracing::warn!("settings not saved: {e:#}");
    }
}

fn settings_path() -> PathBuf {
    nuvira_transport::identity::data_dir().join("app.json")
}

pub(crate) fn load_settings() -> Settings {
    load_settings_from(&settings_path())
}

pub(crate) fn save_settings(settings: &Settings) -> anyhow::Result<()> {
    save_settings_to(&settings_path(), settings)
}

/// The settings in `path`; none yet: the defaults. A file that cannot be read
/// (cut short by a crash in an older version, edited by hand) is kept aside as
/// `app.json.bad`, said in the log, and replaced with
/// [`Settings::after_a_bad_file`].
fn load_settings_from(path: &std::path::Path) -> Settings {
    let problem = match std::fs::read_to_string(path) {
        // Editors such as Notepad (and PowerShell 5) may add a UTF-8 byte order mark.
        Ok(text) => match serde_json::from_str::<Settings>(text.trim_start_matches('\u{feff}')) {
            Ok(mut settings) => {
                settings.token =
                    settings.token_protected.as_deref().map(local_book::unprotect).filter(|t| !t.is_empty());
                if unreadable_token_is_new(settings.token_protected.as_deref(), settings.token.is_some()) {
                    // Another user's or computer's, or the key store locked:
                    // signed out, as after a sign-out.
                    warn!("the saved address book sign-in cannot be read here: sign in again");
                }
                if let Some(plain) = settings.plain_token.take() {
                    // Saved by an earlier version: from now on protected.
                    settings.token = Some(plain);
                    match save_settings_to(path, &settings) {
                        Ok(()) => info!("address book sign-in in {} now protected", path.display()),
                        Err(e) => warn!("settings not saved: {e:#}"),
                    }
                }
                return settings;
            }
            Err(e) => e.to_string(),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Settings::default(),
        Err(e) => e.to_string(),
    };
    let settings = Settings::after_a_bad_file();
    let aside = path.with_extension("json.bad");
    match std::fs::rename(path, &aside) {
        Ok(()) => {
            tracing::error!(
                "{} could not be read ({problem}): kept as {}; the permissions of this PC are off until chosen again",
                path.display(),
                aside.display()
            );
            if let Err(e) = save_settings_to(path, &settings) {
                warn!("settings not saved: {e:#}");
            }
        }
        Err(e) => tracing::error!(
            "{} could not be read ({problem}) nor kept aside ({e}): the permissions of this PC are off",
            path.display()
        ),
    }
    settings
}

/// Whether a saved sign-in that cannot be read is to be said in the log: once
/// for each saved sign-in, not at every load of the settings (several a
/// second at the start, then every 20 s). It stays in `app.json`, not
/// dropped: a locked keyring (Linux, macOS) or a profile not loaded yet
/// (Windows) opens later, and then the person is signed in again with no new
/// sign-in; the next sign-in or a sign-out replaces it. Read again, the next
/// failure is said again.
fn unreadable_token_is_new(protected: Option<&str>, readable: bool) -> bool {
    static SAID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    unreadable_token_is_new_in(&mut SAID.lock().unwrap_or_else(|e| e.into_inner()), protected, readable)
}

fn unreadable_token_is_new_in(said: &mut Option<String>, protected: Option<&str>, readable: bool) -> bool {
    match protected {
        Some(protected) if !readable => {
            if said.as_deref() == Some(protected) {
                return false;
            }
            *said = Some(protected.to_string());
            true
        }
        _ => {
            *said = None;
            false
        }
    }
}

/// Written aside and renamed: a crash halfway leaves the previous file whole.
/// The sign-in token only protected; on Linux and macOS the file is the
/// person's alone (0600).
fn save_settings_to(path: &std::path::Path, settings: &Settings) -> anyhow::Result<()> {
    let mut stored = settings.clone();
    stored.plain_token = None;
    stored.token_protected = match &settings.token {
        // The same token as loaded: its protected text as it is.
        Some(token)
            if settings.token_protected.as_deref().map(local_book::unprotect).as_deref() == Some(token) =>
        {
            settings.token_protected.clone()
        }
        Some(token) => match local_book::protect(token) {
            Ok(protected) => Some(protected),
            Err(e) => {
                warn!("address book sign-in not saved (it cannot be protected here: {e})");
                None
            }
        },
        None => None,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension("json.part");
    let text = serde_json::to_string_pretty(&stored)?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(&part);
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)?;
        file.write_all(text.as_bytes())?;
    }
    #[cfg(not(unix))]
    std::fs::write(&part, text)?;
    std::fs::rename(&part, path)?;
    Ok(())
}

/// Folder where the session window saves the recordings.
pub(crate) fn record_dir(settings: &Settings) -> PathBuf {
    settings.record_dir.as_ref().map(PathBuf::from).unwrap_or_else(nuvira_viewer::default_recording_dir)
}

/// The invitation's code and server in a program's file name (`invite=`).
pub(crate) fn file_invite(exe: &str) -> Option<(String, String)> {
    let name = std::path::Path::new(exe).file_name()?.to_string_lossy().into_owned();
    let config = file_config(&name);
    Some((config.invite?, config.server.unwrap_or_default()))
}

/// Longest name of the person asking for support, in characters.
const CONTACT_NAME_MAX: usize = 64;
/// Longest e-mail address (RFC 5321 path limit), in bytes.
const CONTACT_EMAIL_MAX: usize = 254;

/// The name and e-mail address typed for a support request, trimmed. Both may
/// be empty. Not good: the i18n key that says why.
pub(crate) fn check_contact(name: &str, email: &str) -> Result<(String, String), &'static str> {
    let (name, email) = (name.trim(), email.trim());
    if name.chars().count() > CONTACT_NAME_MAX || name.chars().any(char::is_control) {
        return Err("support.name_bad");
    }
    if !email.is_empty() && !plausible_email(email) {
        return Err("support.email_bad");
    }
    Ok((name.to_string(), email.to_string()))
}

/// Looks like an address: one `@`, something on both sides, a dot inside the
/// domain, no spaces. Whether it exists is the helpdesk's business.
fn plausible_email(email: &str) -> bool {
    if email.len() > CONTACT_EMAIL_MAX || email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else { return false };
    !local.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains("..")
}

/// The name and e-mail address of the last support request ("" none).
pub(crate) fn saved_contact() -> (String, String) {
    let settings = load_settings();
    (settings.support_name.unwrap_or_default(), settings.support_email.unwrap_or_default())
}

/// Remembers who asked for support (checked with [`check_contact`]); emptied
/// fields are forgotten.
pub(crate) fn remember_contact(name: &str, email: &str) {
    let mut settings = load_settings();
    if set_contact(&mut settings, name, email)
        && let Err(e) = save_settings(&settings)
    {
        warn!("settings not saved: {e:#}");
    }
}

/// Puts the contact in `settings`: true if it changed.
fn set_contact(settings: &mut Settings, name: &str, email: &str) -> bool {
    let some = |v: &str| (!v.is_empty()).then(|| v.to_string());
    let (name, email) = (some(name), some(email));
    if settings.support_name == name && settings.support_email == email {
        return false;
    }
    settings.support_name = name;
    settings.support_email = email;
    true
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        FileConfig, check_contact, file_config, load_settings_from, pick_service_key, save_settings_to,
        set_contact, unreadable_token_is_new_in,
    };
    use crate::Settings;

    const KEY: &str = "eb4a40cdaac1e2d3948c053723f7a42f9aa6bcbcc7520f228cea427a15070fe3";

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nuvira-app-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// APP-10: settings written whole or not at all; a file cut short is kept
    /// aside and the permissions of the PC stay off, not on.
    #[test]
    fn bad_settings_file_kept_aside() {
        let dir = test_dir("settings");
        let path = dir.join("app.json");
        // None yet: the defaults.
        let fresh = load_settings_from(&path);
        assert!(!fresh.no_terminal && fresh.server.is_empty());

        let saved = Settings { server: "nuvira.example.com".into(), no_print: true, ..Settings::default() };
        save_settings_to(&path, &saved).unwrap();
        assert!(!path.with_extension("json.part").exists(), "renamed into place");
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.server, "nuvira.example.com");
        assert!(loaded.no_print && !loaded.no_terminal);

        // Cut short, as by a crash in the middle of a write in place.
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, &text[..text.len() / 2]).unwrap();
        let loaded = load_settings_from(&path);
        assert!(
            loaded.no_privacy
                && loaded.no_terminal
                && loaded.no_tunnel
                && loaded.no_print
                && loaded.no_recording
        );
        assert_eq!(
            std::fs::read_to_string(path.with_extension("json.bad")).unwrap(),
            &text[..text.len() / 2]
        );
        // Saved at once: the next start does not fall back to the open defaults.
        let again = load_settings_from(&path);
        assert!(again.no_terminal && again.no_recording);
        // Not text at all.
        std::fs::write(&path, [0xffu8, 0xfe, 0x00]).unwrap();
        assert!(load_settings_from(&path).no_tunnel);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// APP-6: the sign-in token is saved protected; a plain one of an older
    /// version is read once and saved protected.
    #[test]
    fn token_saved_protected() {
        let dir = test_dir("token");
        let path = dir.join("app.json");
        let token = "0123456789abcdef-token";
        std::fs::write(&path, format!(r#"{{"server": "nuvira.example.com", "token": "{token}"}}"#)).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.token.as_deref(), Some(token));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(token) && !text.contains("\"token\""), "{text}");
        assert!(text.contains("\"token_protected\""), "{text}");
        assert_eq!(load_settings_from(&path).token.as_deref(), Some(token));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // A new sign-in, then a sign-out.
        let mut settings = load_settings_from(&path);
        settings.token = Some("another".into());
        save_settings_to(&path, &settings).unwrap();
        assert_eq!(load_settings_from(&path).token.as_deref(), Some("another"));
        settings.token = None;
        save_settings_to(&path, &settings).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("token"), "{text}");
        assert_eq!(load_settings_from(&path).token, None);

        // Protected for someone else (or garbage): signed out, nothing else lost.
        std::fs::write(&path, r#"{"server": "s", "no_print": true, "token_protected": "dpapi:00"}"#).unwrap();
        let loaded = load_settings_from(&path);
        assert_eq!(loaded.token, None);
        assert!(loaded.no_print && loaded.server == "s");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// B16: a saved sign-in that cannot be read is said once, not at every load.
    #[test]
    fn unreadable_token_said_once() {
        let mut said = None;
        let mut new =
            |protected: Option<&str>, readable| unreadable_token_is_new_in(&mut said, protected, readable);
        assert!(new(Some("key:aa"), false));
        assert!(!new(Some("key:aa"), false));
        assert!(!new(Some("key:aa"), false));
        // Another saved sign-in that cannot be read either: said.
        assert!(new(Some("key:bb"), false));
        assert!(!new(Some("key:bb"), false));
        // Readable again (keyring unlocked), then locked again: said again.
        assert!(!new(Some("key:bb"), true));
        assert!(new(Some("key:bb"), false));
        // Signed out: nothing to say, and a later failure is said.
        assert!(!new(None, false));
        assert!(new(Some("key:bb"), false));
    }

    #[test]
    fn the_service_gets_the_pinned_key() {
        let other = "1".repeat(64);
        let pinned = |s: &str| (s == "nas.example").then(|| other.clone());
        // The settings' own key wins.
        assert_eq!(pick_service_key("nas.example", Some(KEY), pinned).as_deref(), Some(KEY));
        // None in the settings (or a broken one): the one pinned at the first connection.
        assert_eq!(pick_service_key("nas.example", None, pinned), Some(other.clone()));
        assert_eq!(pick_service_key("nas.example", Some("123"), pinned), Some(other.clone()));
        // Never seen: none, the service checks it at its first connection.
        assert_eq!(pick_service_key("new.example", None, pinned), None);
        // The public server: its key is built in, nothing to give.
        let never = |_: &str| -> Option<String> { panic!("the public server's key is built in") };
        assert_eq!(pick_service_key("", None, never), None);
        assert_eq!(pick_service_key("Connect.NuviraHub.dev:21116", None, never), None);
    }

    #[test]
    fn server_from_the_file_name() {
        let server = |name: &str| file_config(name).server;
        assert_eq!(server("nuvira.exe"), None);
        assert_eq!(server("nuvira-host=alexbn.ddns.net.exe").as_deref(), Some("alexbn.ddns.net"));
        assert_eq!(server("Nuvira-host=10.0.0.5,port=21117.EXE").as_deref(), Some("10.0.0.5:21117"));
        // Repeated download.
        assert_eq!(server("nuvira-host=alexbn.ddns.net (2).exe").as_deref(), Some("alexbn.ddns.net"));
        // A bad port or key is ignored, the rest is kept.
        let c = file_config(&format!("nuvira-host=a.example,port=99999,key={KEY}.exe"));
        assert_eq!((c.server.as_deref(), c.server_key.as_deref()), (Some("a.example"), Some(KEY)));
        assert_eq!(file_config("nuvira-host=a.example,key=123.exe").server_key, None);
        // Without host nothing applies.
        assert_eq!(file_config(&format!("nuvira-key={KEY}.exe")), FileConfig::default());
        // The program of an invitation's page.
        let c = file_config(&format!(
            "NuviraHub-host=nuvira.example.com,port=21216,key={KEY},invite=abcdefghjk (1).exe"
        ));
        assert_eq!(
            (c.server.as_deref(), c.invite.as_deref()),
            (Some("nuvira.example.com:21216"), Some("abcdefghjk"))
        );
        assert_eq!(file_config("NuviraHub-host=a.example,invite=short.exe").invite, None);
    }

    /// Who asks for support: trimmed, optional, a plausible address or nothing.
    #[test]
    fn support_contact_checked() {
        assert_eq!(check_contact("", ""), Ok((String::new(), String::new())));
        assert_eq!(
            check_contact("  Anna Rossi ", " anna.rossi@example.co.uk "),
            Ok(("Anna Rossi".into(), "anna.rossi@example.co.uk".into()))
        );
        assert_eq!(check_contact("Anna", ""), Ok(("Anna".into(), String::new())));
        assert_eq!(check_contact("", "a@b.it"), Ok((String::new(), "a@b.it".into())));
        // 64 characters (not bytes) at most.
        assert!(check_contact(&"è".repeat(64), "").is_ok());
        assert_eq!(check_contact(&"a".repeat(65), ""), Err("support.name_bad"));
        assert_eq!(check_contact("Anna\u{7}", ""), Err("support.name_bad"));
        for bad in [
            "anna",
            "@example.com",
            "anna@",
            "anna@example",
            "anna@@example.com",
            "anna@b@example.com",
            "anna rossi@example.com",
            "anna@.example.com",
            "anna@example.com.",
            "anna@example..com",
        ] {
            assert_eq!(check_contact("", bad), Err("support.email_bad"), "{bad}");
        }
        let long = format!("{}@example.com", "a".repeat(254 - "@example.com".len()));
        assert!(check_contact("", &long).is_ok());
        assert_eq!(check_contact("", &format!("a{long}")), Err("support.email_bad"));
    }

    /// Remembered in app.json; emptied fields forgotten; old files have none.
    #[test]
    fn support_contact_remembered() {
        let dir = test_dir("contact");
        let path = dir.join("app.json");
        std::fs::write(&path, r#"{"server":"s"}"#).unwrap();
        let mut settings = load_settings_from(&path);
        assert!(settings.support_name.is_none() && settings.support_email.is_none());
        assert!(!set_contact(&mut settings, "", ""), "nothing to save");
        assert!(set_contact(&mut settings, "Anna", "anna@example.com"));
        save_settings_to(&path, &settings).unwrap();
        let mut loaded = load_settings_from(&path);
        assert_eq!(loaded.support_name.as_deref(), Some("Anna"));
        assert_eq!(loaded.support_email.as_deref(), Some("anna@example.com"));
        assert!(!set_contact(&mut loaded, "Anna", "anna@example.com"));
        assert!(set_contact(&mut loaded, "Anna", ""));
        save_settings_to(&path, &loaded).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("support_name") && !text.contains("support_email"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
