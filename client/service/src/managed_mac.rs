//! macOS: unattended access installed for the **whole Mac** by an administrator
//! or an MDM (Jamf, Intune, Kandji, Mosyle): the `.pkg` package runs
//!
//! ```text
//! sudo /Applications/NuviraHub.app/Contents/MacOS/nuvira service deploy [--server HOST] [--server-key FP] [--password-hash HASH | --password-file FILE] [--profile CODE]
//! sudo /Applications/NuviraHub.app/Contents/MacOS/nuvira service deploy --remove
//! ```
//!
//! The counterpart of the Linux one (`managed_linux.rs`), with launchd:
//!
//! - the device key and the permanent password's hash are made by root in
//!   `/Library/Application Support/NuviraHub` (root only), where the sign-in
//!   screen's agent reads them: the ID is the Mac's;
//! - a LaunchDaemon, `io.github.nuvira-hub.nuvira.managed` (`nuvira service
//!   managed-run`, root), follows the person in front of the Mac (the console
//!   user, also with fast user switching): it hands them a copy of the key, the
//!   server and the hash in `/var/run/nuvira-session-<uid>` and starts the agent in
//!   their session; when another person comes to the front, it stops that agent
//!   and removes the copy, so only one agent at a time has the ID;
//! - the agent is a LaunchAgent of the system (`/Library/LaunchAgents`, label
//!   `io.github.nuvira-hub.nuvira.managed-agent`), run by launchd as each person
//!   in their desktop session: the same signed program of the app's bundle, so the
//!   Screen Recording and Accessibility permissions (system-wide on macOS) hold;
//! - the organisation's settings come from a configuration profile (managed
//!   preferences of `io.github.nuvira-hub.nuvira`, module `policy`), checked every
//!   minute;
//! - `/Library/Application Support/io.github.nuvira-hub.nuvira/managed.json`
//!   (readable by everyone) tells the app: server fixed, no Install or Remove.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::policy::Policy;
use crate::signin::{self, SYSTEM_DIR, Settings};
use crate::unix_shared::{is_handed_copy, read_user_file, write_private};

/// Readable by everyone: the installation's state and the Pro customisation.
pub const PUBLIC_DIR: &str = "/Library/Application Support/io.github.nuvira-hub.nuvira";
pub const STATE_FILE: &str = "/Library/Application Support/io.github.nuvira-hub.nuvira/managed.json";
pub const DAEMON_LABEL: &str = "io.github.nuvira-hub.nuvira.managed";
pub const AGENT_LABEL: &str = "io.github.nuvira-hub.nuvira.managed-agent";
/// The app started hidden at every login, for its menu bar icon (tray icon).
pub const APP_LABEL: &str = "io.github.nuvira-hub.nuvira.app-at-login";
const BUNDLE_ID: &str = "io.github.nuvira-hub.nuvira";
const LOG: &str = "/Library/Logs/NuviraHub/managed.log";
const SESSION_PREFIX: &str = "nuvira-session-";
const HASH_VAR: &str = "NUVIRA_PASSWORD_HASH=";

fn daemon_plist() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchDaemons/{DAEMON_LABEL}.plist"))
}

fn agent_plist() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchAgents/{AGENT_LABEL}.plist"))
}

fn app_plist() -> PathBuf {
    PathBuf::from(format!("/Library/LaunchAgents/{APP_LABEL}.plist"))
}

/// The app, hidden (`--hidden`: only its menu bar icon), at every person's login.
/// Not kept alive: Quit in the icon's menu quits it until the next login.
fn app_definition(exe: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
         <plist version=\"1.0\">
<dict>
         	<key>Label</key>
	<string>{APP_LABEL}</string>
         	<key>AssociatedBundleIdentifiers</key>
	<array>
		<string>{BUNDLE_ID}</string>
	</array>
         	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>--hidden</string>
	</array>
         	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
         	<key>ProcessType</key>
	<string>Interactive</string>
         	<key>RunAtLoad</key>
	<true/>
         </dict>
</plist>
",
        exe = xml(&exe.display().to_string()),
    )
}

pub fn installed() -> bool {
    Path::new(STATE_FILE).exists()
}

/// What the app may know of the installation (no password).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct State {
    pub server: String,
    #[serde(default)]
    pub server_key: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
}

pub fn state() -> Option<State> {
    serde_json::from_str(&std::fs::read_to_string(STATE_FILE).ok()?).ok()
}

/// What the agent of a person's session gets (`agent.json` in their copy).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct SessionAgent {
    server: String,
    server_key: Option<String>,
    password_hash: String,
    /// `NUVIRA_MAC_KEYBOARD` for the agent (the profile's `Keyboard`).
    #[serde(default)]
    keyboard: Option<String>,
}

pub use crate::unix_shared::Deployed;

#[derive(Debug, Default)]
pub struct DeployOptions {
    pub server: Option<String>,
    pub server_key: Option<String>,
    pub password: Option<String>,
    pub password_hash: Option<String>,
    pub profile: Option<String>,
}

fn service_env() -> PathBuf {
    Path::new(SYSTEM_DIR).join("service.env")
}

fn write_hash(hash: &str) -> Result<()> {
    write_private(&service_env(), &format!("{HASH_VAR}{hash}\n"))
}

fn write_public(path: &Path, text: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    let partial = path.with_extension("new");
    std::fs::write(&partial, text)?;
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&partial, path).with_context(|| path.display().to_string())
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("/bin/launchctl").args(args).output().context("launchctl")
}

/// `bootstrap` right after a `bootout` can fail while launchd is still taking the
/// old job down: tried again for a few seconds.
fn bootstrap(domain: &str, plist: &Path) -> Result<()> {
    let plist = plist.display().to_string();
    let mut last = String::new();
    for _ in 0..10 {
        let out = launchctl(&["bootstrap", domain, &plist])?;
        if out.status.success() {
            return Ok(());
        }
        last = String::from_utf8_lossy(&out.stderr).trim().to_string();
        std::thread::sleep(Duration::from_millis(500));
    }
    bail!("launchctl bootstrap {domain} {plist}: {last}")
}

/// The program must be the one inside the app's bundle in /Applications (the
/// permissions are the bundle's, and only an administrator can replace it there).
fn check_program(exe: &Path) -> Result<()> {
    let path = exe.to_string_lossy();
    if !path.starts_with("/Applications/") || path.contains("/AppTranslocation/") {
        bail!("run the program inside /Applications/NuviraHub.app (the .pkg puts it there)");
    }
    Ok(())
}

fn daemon_definition(exe: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         \t<key>Label</key>\n\t<string>{DAEMON_LABEL}</string>\n\
         \t<key>AssociatedBundleIdentifiers</key>\n\t<array>\n\t\t<string>{BUNDLE_ID}</string>\n\t</array>\n\
         \t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{exe}</string>\n\t\t<string>service</string>\n\t\t<string>managed-run</string>\n\t</array>\n\
         \t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>KeepAlive</key>\n\t<true/>\n\
         \t<key>ThrottleInterval</key>\n\t<integer>5</integer>\n\
         \t<key>StandardErrorPath</key>\n\t<string>{LOG}</string>\n\
         \t<key>StandardOutPath</key>\n\t<string>{LOG}</string>\n\
         </dict>\n</plist>\n",
        exe = xml(&exe.display().to_string()),
    )
}

/// The agent of every person's desktop session. Not started again after a clean
/// exit: `session-agent` ends at once in a session without the copy (not the one
/// in front), and the daemon starts it when it is (and again when the agent of the
/// person in front ends by itself, see `run`).
fn agent_definition(exe: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         \t<key>Label</key>\n\t<string>{AGENT_LABEL}</string>\n\
         \t<key>AssociatedBundleIdentifiers</key>\n\t<array>\n\t\t<string>{BUNDLE_ID}</string>\n\t</array>\n\
         \t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{exe}</string>\n\t\t<string>service</string>\n\t\t<string>session-agent</string>\n\t</array>\n\
         \t<key>LimitLoadToSessionType</key>\n\t<string>Aqua</string>\n\
         \t<key>ProcessType</key>\n\t<string>Interactive</string>\n\
         \t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n\
         \t<key>ThrottleInterval</key>\n\t<integer>5</integer>\n\
         </dict>\n</plist>\n",
        exe = xml(&exe.display().to_string()),
    )
}

/// `nuvira service deploy` (as root; the `.pkg` runs it): installs or updates.
/// What is not given is kept (also from the person's own installation, whose ID
/// the Mac takes over), or made the first time; the policies win over everything.
pub fn deploy(opts: DeployOptions) -> Result<Deployed> {
    signin::ensure_root()?;
    let exe = std::env::current_exe().context("program path")?;
    check_program(&exe)?;
    let given = |v: Option<String>| v.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let previous = signin::load_settings().ok();
    let dir = Path::new(SYSTEM_DIR);
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let key = dir.join("device.key");
    load_device_key(&key)?;
    std::os::unix::fs::chown(&key, Some(0), Some(0))?;
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;

    // The organisation's policies win: with their password no other one is made
    // (a password printed by the package's script would not work).
    let policy = crate::policy::read();
    let mut generated = None;
    let hash = match (given(opts.password_hash), given(opts.password)) {
        (Some(hash), _) if nuvira_secret::is_valid_hash(&hash) => Some(hash),
        (Some(_), _) => bail!("--password-hash is not a hash made by `nuvira service password-hash`"),
        (None, Some(password)) if password.chars().count() < 8 => bail!("the password must have at least 8 characters"),
        (None, Some(password)) => Some(nuvira_secret::hash(&password)),
        (None, None) => None,
    };
    match hash {
        Some(hash) => write_hash(&hash)?,
        None if signin::password_hash().is_ok() || policy.password_hash.is_some() => {}
        None => {
            let password = crate::random_password();
            write_hash(&nuvira_secret::hash(&password))?;
            generated = Some(password);
        }
    }

    let server = given(opts.server).or(previous.as_ref().map(|p| p.server.clone())).unwrap_or_default();
    let server_key = given(opts.server_key).or_else(|| {
        previous.as_ref().filter(|p| p.server.eq_ignore_ascii_case(&server)).and_then(|p| p.server_key.clone())
    });
    let mut settings = Settings {
        server,
        server_key,
        managed: true,
        profile: given(opts.profile).or(previous.as_ref().and_then(|p| p.profile.clone())),
        app: None,
    };
    apply_policy(&mut settings, &policy)?;

    if let Some(logs) = Path::new(LOG).parent() {
        std::fs::create_dir_all(logs)?;
    }
    signin::install_job(&exe, &settings)?;
    if crate::cups::available() && !crate::cups::installed() {
        match crate::cups::install() {
            Ok(done) => info!("{done}"),
            Err(e) => warn!("NuviraHub printer not installed: {e:#}"),
        }
    }
    if let Err(e) = crate::hid::install(&exe) {
        warn!("virtual keyboard for the lock screen not installed: {e:#}");
    } else if let Err(e) = signin::remove_program_copy() {
        // Of a person's earlier installation: root's jobs now run this app.
        warn!("{e:#}");
    }
    write_public(&agent_plist(), &agent_definition(&exe))?;
    // From the next login (not started now: the person may have the app open).
    if let Err(e) = write_public(&app_plist(), &app_definition(&exe)) {
        warn!("app not started at login: {e:#}");
    }
    write_public(&daemon_plist(), &daemon_definition(&exe))?;
    // The daemon last: it hands the ID to whoever is in front of the Mac.
    let _ = launchctl(&["bootout", &format!("system/{DAEMON_LABEL}")]);
    bootstrap("system", &daemon_plist())?;
    info!(server = settings.server, "installed for the whole Mac");
    Ok(Deployed { generated, server: settings.server })
}

/// How long `deploy` waits for the System keychain to open the Mac's key.
const KEY_WAIT: Duration = Duration::from_secs(30);

/// The Mac's device key, made the first time. One protected in the System keychain
/// by a NuviraHub of another signer (a test or self-built copy, another
/// certificate) never opens for this one: the package's script waited for it
/// without end and the installation hung with no message. It now fails after
/// [`KEY_WAIT`] and says what to do.
fn load_device_key(key: &Path) -> Result<()> {
    match nuvira_transport::identity::Identity::load_or_create_within(key, Some(KEY_WAIT)) {
        Ok(_) => Ok(()),
        Err(e) if e.downcast_ref::<nuvira_transport::identity::KeyringLocked>().is_some() => {
            bail!("{}", key_refused(key))
        }
        Err(e) => Err(e).context("the Mac's device key"),
    }
}

fn key_refused(key: &Path) -> String {
    format!(
        "the Mac's device key {} could not be opened within {} s: the System keychain keeps it for a \
         NuviraHub signed by someone else (a test or self-built copy). Install that copy's package \
         again, or move the file aside and install again: the Mac gets a new ID.",
        key.display(),
        KEY_WAIT.as_secs()
    )
}

/// `nuvira service deploy --remove` (as root): the Mac keeps its ID, password and
/// server in `/Library/Application Support/NuviraHub` for a later installation
/// (delete the folder to forget them).
pub fn remove() -> Result<()> {
    signin::ensure_root()?;
    let mut errors = Vec::new();
    let _ = launchctl(&["bootout", &format!("system/{DAEMON_LABEL}")]);
    for uid in leftovers() {
        release(uid);
    }
    // The agent's job in every session it was loaded in, and the app's at login
    // (its bootout ends the hidden app it started).
    for uid in gui_sessions() {
        let _ = launchctl(&["bootout", &format!("gui/{uid}/{AGENT_LABEL}")]);
        let _ = launchctl(&["bootout", &format!("gui/{uid}/{APP_LABEL}")]);
    }
    // Then the app opened by hand, its viewers and anything else of this program:
    // as TeamViewer, AnyDesk, Splashtop and RustDesk do on removal, nothing of
    // NuviraHub keeps running (it ran until the person logged out).
    match std::env::current_exe() {
        Ok(exe) => {
            let ended = crate::quit::end_copies(&exe);
            if !ended.is_empty() {
                info!(?ended, "NuviraHub's running copies ended");
            }
        }
        Err(e) => errors.push(format!("program path: {e}")),
    }
    if let Err(e) = signin::remove(true) {
        errors.push(format!("sign-in screen: {e:#}"));
    }
    let files = [daemon_plist(), agent_plist(), app_plist(), PathBuf::from(STATE_FILE)];
    for path in files.into_iter().chain(crate::branding::installed_files()) {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => errors.push(format!("{}: {e}", path.display())),
            _ => {}
        }
    }
    let _ = std::fs::remove_dir(PUBLIC_DIR);
    if let Err(e) = crate::hid::uninstall() {
        errors.push(format!("lock screen keyboard: {e:#}"));
    }
    if let Err(e) = crate::cups::uninstall() {
        errors.push(format!("printer: {e:#}"));
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
    info!("installation for the whole Mac removed");
    Ok(())
}

/// The policies over the settings, saved; `managed.json` brought up to date.
pub(crate) fn apply_policy(settings: &mut Settings, policy: &Policy) -> Result<()> {
    let before = settings.clone();
    if let Some(server) = &policy.server
        && !server.eq_ignore_ascii_case(&settings.server)
    {
        settings.server = server.clone();
        settings.server_key = None;
    }
    if policy.server_key.is_some() {
        settings.server_key = policy.server_key.clone();
    }
    // The profile's policy is not saved over the installation's own profile
    // (`OnRemoval::Local`): taking the policy away brings that one back.
    if *settings != before {
        info!(server = settings.server, "settings from the organisation's profile applied");
        signin::save_settings(settings)?;
    }
    if let Some(hash) = &policy.password_hash
        && signin::password_hash().ok().as_ref() != Some(hash)
    {
        info!("permanent password from the organisation's profile applied");
        write_hash(hash)?;
    }
    let state = State {
        server: settings.server.clone(),
        server_key: settings.server_key.clone(),
        profile: crate::policy::in_force(&policy.profile, &settings.profile),
    };
    if self::state().as_ref() != Some(&state) {
        write_public(Path::new(STATE_FILE), &serde_json::to_string_pretty(&state)?)?;
    }
    Ok(())
}

fn session_dir(uid: u32) -> PathBuf {
    PathBuf::from(format!("/var/run/{SESSION_PREFIX}{uid}"))
}

fn leftovers() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/var/run") else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix(SESSION_PREFIX)?.parse().ok())
        .collect()
}

/// The people with a desktop session (launchd's `gui/<uid>` domains).
fn gui_sessions() -> Vec<u32> {
    let Ok(out) = Command::new("/usr/bin/who").output() else { return Vec::new() };
    let mut uids: Vec<u32> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.split_whitespace().nth(1) == Some("console"))
        .filter_map(|l| uid_of(l.split_whitespace().next()?))
        .collect();
    uids.sort_unstable();
    uids.dedup();
    uids
}

fn uid_of(user: &str) -> Option<u32> {
    let name = std::ffi::CString::new(user).ok()?;
    // SAFETY: getpwnam returns a pointer into static storage or NULL; read at once.
    unsafe {
        let pw = libc::getpwnam(name.as_ptr());
        if pw.is_null() { None } else { Some((*pw).pw_uid) }
    }
}

fn primary_gid(uid: u32) -> u32 {
    // SAFETY: as in `uid_of`.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() { 20 } else { (*pw).pw_gid }
    }
}

fn session_agent_for(settings: &Settings, hash: &str, keyboard: Option<&str>) -> SessionAgent {
    SessionAgent {
        server: settings.server.clone(),
        server_key: settings.server_key.clone(),
        password_hash: hash.to_string(),
        keyboard: keyboard.map(str::to_string),
    }
}

fn up_to_date(uid: u32, settings: &Settings, hash: &str, keyboard: Option<&str>) -> bool {
    let dir = session_dir(uid);
    // The folder is the person's by now: read with care (`read_user_file`).
    let agent = read_user_file(&dir.join("agent.json"))
        .and_then(|t| serde_json::from_str::<SessionAgent>(&t).ok());
    agent == Some(session_agent_for(settings, hash, keyboard))
        // A copy written before 0.21 (plain) is handed again, as a handed-over one,
        // before the agent protects it for itself and root can no longer compare it.
        && is_handed_copy(&dir.join("device.key"), &Path::new(SYSTEM_DIR).join("device.key"))
}

fn hand_over(uid: u32, settings: &Settings, hash: &str, keyboard: Option<&str>) -> Result<()> {
    let gid = primary_gid(uid);
    let dir = session_dir(uid);
    let _ = std::fs::remove_dir_all(&dir);
    // Under /var/run, which only root can write: nobody can put a link there first.
    std::fs::create_dir(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let key = dir.join("device.key");
    nuvira_transport::identity::hand_over(&Path::new(SYSTEM_DIR).join("device.key"), &key).context("device.key")?;
    write_private(&dir.join("agent.json"), &serde_json::to_string(&session_agent_for(settings, hash, keyboard))?)?;
    // Before the folder is the person's: the daemon's crash files, for their agent to send.
    if let Err(e) = crate::unix_shared::hand_crash_files(Path::new(SYSTEM_DIR), &dir, uid, gid) {
        tracing::warn!("crash files of the service not handed over: {e:#}");
    }
    for path in [&key, &dir.join("agent.json"), &dir] {
        std::os::unix::fs::chown(path, Some(uid), Some(gid))?;
    }
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600))?;
    // Loaded at the person's sign-in when the job was already there; otherwise
    // (installed while they were signed in) loaded now.
    let job = format!("gui/{uid}/{AGENT_LABEL}");
    if launchctl(&["print", &job])?.status.success() {
        let out = launchctl(&["kickstart", "-k", &job])?;
        if !out.status.success() {
            bail!("launchctl kickstart {job}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
    } else {
        bootstrap(&format!("gui/{uid}"), &agent_plist())?;
    }
    Ok(())
}

/// Stops the agent of `uid`'s session and removes their copy (first the copy:
/// launchd starts the agent again after the signal, and without it it ends).
fn release(uid: u32) {
    let _ = std::fs::remove_dir_all(session_dir(uid));
    let _ = launchctl(&["kill", "SIGTERM", &format!("gui/{uid}/{AGENT_LABEL}")]);
}

/// Whether `launchctl print` of a job says it runs now (its own `state` line;
/// the nested ones, of its sockets and the like, say `active`).
fn job_running(print: &str) -> bool {
    print.lines().any(|line| line.trim() == "state = running")
}

/// `nuvira service managed-run`, the LaunchDaemon: the organisation's profile,
/// the Pro customisation and the ID for the person in front of the Mac.
pub fn run() -> Result<()> {
    signin::ensure_root().context("managed-run is started by launchd as root")?;
    let _ = tracing_subscriber::fmt().with_ansi(false).try_init();
    let mut settings = signin::load_settings()?;
    let policy = crate::policy::read();
    apply_policy(&mut settings, &policy)?;
    spawn_profile(&settings);
    spawn_managed_updates(&settings);
    let hash = signin::password_hash()?;
    let keyboard = policy.keyboard.as_deref();
    let mut leftovers = leftovers();
    let mut current: Option<u32> = None;
    let mut retry_at = Instant::now();
    let mut next_policy_check = Instant::now() + Duration::from_secs(60);
    let mut next_agent_check = Instant::now() + Duration::from_secs(5);
    let mut agent_down = false;
    loop {
        let wanted = signin::console_uid();
        for uid in std::mem::take(&mut leftovers) {
            if Some(uid) == wanted && current.is_none() && up_to_date(uid, &settings, &hash, keyboard) {
                info!(uid, "the agent of the person in front keeps the Mac's ID");
                current = Some(uid);
            } else {
                release(uid);
            }
        }
        if wanted != current {
            if let Some(old) = current.take() {
                info!(uid = old, "the person is no longer in front of the Mac: their agent ends");
                release(old);
            }
            if let Some(uid) = wanted
                && Instant::now() >= retry_at
            {
                match hand_over(uid, &settings, &hash, keyboard) {
                    Ok(()) => {
                        info!(uid, "the Mac's ID handed to the agent of the person in front");
                        current = Some(uid);
                    }
                    Err(e) => {
                        warn!(uid, "agent of the person in front not started: {e:#}");
                        release(uid);
                        retry_at = Instant::now() + Duration::from_secs(10);
                    }
                }
            }
        }
        // The agent of the person in front ended by itself (a quit from Activity
        // Monitor or `kill` is a clean exit, which its job does not start again):
        // started again, as systemd's Restart=always does on Linux. Seen down twice
        // in a row, so that a sign-out in progress is not fought.
        if let Some(uid) = current
            && Instant::now() >= next_agent_check
        {
            next_agent_check = Instant::now() + Duration::from_secs(5);
            let job = format!("gui/{uid}/{AGENT_LABEL}");
            let running = launchctl(&["print", &job])
                .is_ok_and(|out| out.status.success() && job_running(&String::from_utf8_lossy(&out.stdout)));
            if running {
                agent_down = false;
            } else if !agent_down {
                agent_down = true;
            } else if session_dir(uid).join("agent.json").exists() {
                agent_down = false;
                match launchctl(&["kickstart", &job]) {
                    Ok(out) if out.status.success() => {
                        info!(uid, "the agent of the person in front had ended: started again");
                    }
                    Ok(out) => {
                        let why = String::from_utf8_lossy(&out.stderr);
                        warn!(uid, "agent of the person in front not started again: {}", why.trim());
                    }
                    Err(e) => warn!(uid, "agent of the person in front not started again: {e:#}"),
                }
            }
        }
        if Instant::now() >= next_policy_check {
            next_policy_check = Instant::now() + Duration::from_secs(60);
            if !crate::policy::read().same_for_service(&policy) {
                // Started again by launchd within 5 s, with the new settings.
                info!("the organisation's profile changed: starting again with it");
                return Ok(());
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Downloads of the root service's updates, in [`SYSTEM_DIR`]: nobody but root can put
/// a folder or a link there first, or change a checked download before it is installed
/// (APP-8). Not in /Library/Caches, which the admin group can write.
const UPDATE_CACHE: &str = "update";
/// Where they were up to 0.99.22.
const OLD_UPDATE_CACHE: &str = "/Library/Caches/NuviraHub";

/// Somebody has a session in progress on this Mac: the agent of the person in front
/// keeps `busy` in their data folder, the sign-in screen's in root's; a flag left
/// behind by an agent that is gone does not hold.
fn session_in_progress() -> bool {
    let people = std::fs::read_dir("/Users").into_iter().flatten().flatten();
    people
        .map(|home| home.path().join("Library/Application Support/nuvira/busy"))
        .chain([signin::busy_file()])
        .any(|busy| nuvira_update::unix::busy_file_holds(&busy))
}

/// The app installed by the `.pkg` is root's: the people's agents cannot replace
/// it, so this service does (nuvira_update::unix::spawn_root_updates), from
/// the installation's server, never during someone's session. Root's copy of a
/// person's app is updated in the same way by its own service (module `hid`).
pub(crate) fn spawn_updates(server: &str, restarted: Box<dyn Fn() + Send>) {
    // Removed as it is, a link or a folder: never followed.
    let _ = std::fs::remove_dir_all(OLD_UPDATE_CACHE);
    let base = nuvira_update::update_base(nuvira_transport::signal::server_or_public(server), None);
    let cache = Path::new(SYSTEM_DIR).join(UPDATE_CACHE);
    nuvira_update::unix::spawn_root_updates(base, Box::new(session_in_progress), cache, restarted);
}

/// [`spawn_updates`] for the installation for the whole Mac.
fn spawn_managed_updates(settings: &Settings) {
    let restarted = Box::new(|| {
        // The virtual keyboard's daemon runs the same program: started again too.
        let _ = launchctl(&["kickstart", "-k", &format!("system/{}", crate::hid::LABEL)]);
        // launchd (KeepAlive) starts this service again with the new program, which
        // hands the agent back to the person in front; their agent restarts by itself.
        std::process::exit(nuvira_update::unix::RESTART_EXIT);
    });
    spawn_updates(&settings.server, restarted);
}

fn spawn_profile(settings: &Settings) {
    static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    crate::profile::spawn(
        &STOP,
        crate::profile::Target {
            server: settings.server.clone(),
            server_key: settings.server_key.clone(),
            server_ws: None,
            transport: "auto".into(),
            profile: settings.profile.clone(),
            data_dir: SYSTEM_DIR.into(),
        },
    );
}

/// `nuvira service session-agent`, the system's LaunchAgent in a person's desktop
/// session: becomes the agent with the copy the daemon handed over, or ends at once
/// (exit 0, not started again) without it.
pub fn session_agent() -> Result<()> {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let dir = session_dir(uid);
    let Ok(text) = std::fs::read_to_string(dir.join("agent.json")) else {
        let _ = std::io::Write::write_all(&mut std::io::stderr(), concat!("this session does not have the Mac's ID (not the one in front): the daemon starts the agent when it is", "\n").as_bytes());
        return Ok(());
    };
    let agent: SessionAgent = serde_json::from_str(&text)?;
    // The person's own installation gives way (same ID, it would take it back).
    if crate::user::plist_path().is_ok_and(|p| p.exists()) {
        info!("unattended access is now installed for the whole Mac: the person's own installation gives way");
        let _ = Command::new("/bin/launchctl").args(["bootout", &format!("gui/{uid}/{}", crate::user::LABEL)]).output();
        if let Ok(plist) = crate::user::plist_path() {
            let _ = std::fs::remove_file(plist);
        }
        let _ = std::fs::remove_file(crate::unix_shared::env_path());
    }
    crate::hid::activate_quietly();
    let exe = std::env::current_exe().context("program path")?;
    let mut command = Command::new(exe);
    command.args(["agent", "--ipc", "--server", &agent.server]);
    if let Some(key) = &agent.server_key {
        command.args(["--server-key", key]);
    }
    command.arg("--identity").arg(dir.join("device.key")).env("NUVIRA_PASSWORD_HASH", &agent.password_hash);
    if let Some(keyboard) = &agent.keyboard {
        command.env("NUVIRA_MAC_KEYBOARD", keyboard);
    }
    // Into the person's log, as with their own installation.
    if let Some(home) = std::env::var_os("HOME") {
        let log = Path::new(&home).join("Library/Logs/NuviraHub/agent.log");
        if let Some(parent) = log.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&log)
            && let Ok(copy) = file.try_clone()
        {
            command.stdout(file).stderr(copy);
        }
    }
    Err(command.exec()).context("starting the agent")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_key_says_which_file_and_what_to_do() {
        let text = key_refused(Path::new("/Library/Application Support/NuviraHub/device.key"));
        assert!(text.contains("/Library/Application Support/NuviraHub/device.key"));
        assert!(text.contains("30 s"));
        assert!(text.contains("move the file aside"));
    }

    #[test]
    fn job_state_is_read_from_launchctl_print() {
        let down = "gui/501/x = {\n\tstate = not running\n\truns = 2\n\tlast exit code = 0\n\tendpoints = {\n\t\tstate = active\n\t}\n}\n";
        let up = "gui/501/x = {\n\tstate = running\n\tpid = 5044\n\tendpoints = {\n\t\tstate = active\n\t}\n}\n";
        assert!(!job_running(down));
        assert!(job_running(up));
        assert!(!job_running(""));
    }

    #[test]
    fn agent_job_is_not_started_again_after_a_clean_exit() {
        let text = agent_definition(Path::new("/Applications/NuviraHub.app/Contents/MacOS/nuvira"));
        assert!(text.contains("<string>session-agent</string>"));
        assert!(text.contains("<string>Aqua</string>"));
        assert!(text.contains("<key>SuccessfulExit</key>\n\t\t<false/>"));
        assert!(!text.contains("PASSWORD"));
        let daemon = daemon_definition(Path::new("/Applications/NuviraHub.app/Contents/MacOS/nuvira"));
        assert!(daemon.contains("<string>managed-run</string>"));
        assert!(!daemon.contains("LimitLoadToSessionType"));
    }

    #[test]
    fn program_outside_applications_refused() {
        assert!(check_program(Path::new("/Volumes/NuviraHub/NuviraHub.app/Contents/MacOS/nuvira")).is_err());
        assert!(check_program(Path::new("/Applications/NuviraHub.app/Contents/MacOS/nuvira")).is_ok());
    }
}
