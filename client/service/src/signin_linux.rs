//! Linux: unattended access at the **sign-in screen** (the display manager's
//! greeter: LightDM, GDM…). A systemd system service, `nuvira-signin.service`,
//! runs `nuvira service signin-run` as root: it follows the active session of
//! `seat0` (logind) and, while it is a greeter, keeps an agent there:
//!
//! - X11 greeters (LightDM): the agent runs as root on the greeter's X display,
//!   with the X server's own authority file (`-auth` of its command line);
//! - Wayland greeters (GDM): the agent runs as the greeter's user, with its
//!   session bus, and reaches the screen through GNOME's own remote desktop API
//!   (there is no portal at the greeter).
//!
//! The agent has the same ID as the person's one: device key, the server's
//! fingerprint and the permanent password's hash are copied into
//! `/var/lib/nuvira` (root only) when installing. Only one of the two agents may
//! be registered (the server keeps the last connection with an ID): as soon as
//! the active session is a person's one, the greeter's agent ends.
//!
//! The program must not be one a user can replace (it runs as root): from the
//! packages it is `/usr/bin/nuvira`; otherwise a copy goes into
//! `/usr/local/lib/nuvira`, which this service keeps up to date by itself: the
//! person's program is updated by their agent, but root takes nothing from there.
//!
//! The same service blocks the local mouse and keyboard for privacy mode on
//! Wayland, when the person's agent asks (`nuvira_input::local_input`).
//!
//! Installed for the whole computer (`nuvira service deploy`, module `managed`)
//! the ID is the computer's own, kept here, and the service also hands it to the
//! agent of whoever is signed in at the computer, and follows the
//! organisation's policies (`/etc/nuvira/policy.json`).

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

const UNIT: &str = "nuvira-signin.service";
pub(crate) const SYSTEM_DIR: &str = "/var/lib/nuvira";
/// Root's copy of the program, when the person's one is not root's.
const PROGRAM_COPY: &str = "/usr/local/lib/nuvira/nuvira";
/// Files of the person's data folder the greeter's agent needs.
/// `access.json`: the rules of unattended access (who may connect, two-factor
/// code, profiles), which must hold at the sign-in screen too.
const COPIED: [&str; 4] = ["device.key", "servers.txt", "service.env", "access.json"];
/// SDDM on Wayland: the program the greeter's agent runs as, a link to root's
/// program under a path of its own. KWin offers its screen cast and fake input
/// protocols only to the executable named in [`KWIN_DESKTOP`]; a path of its own
/// keeps that authorisation away from `nuvira` itself (docs: nuvira-pro
/// docs/internal/36-sddm-wayland-greeter.md).
const KWIN_PROGRAM: &str = "/usr/local/lib/nuvira/nuvira-greeter";
const KWIN_DESKTOP: &str = "/usr/local/share/applications/nuvira-greeter.desktop";

/// The polkit rule of the technician's restart (`client/app/linux/nuvira-restart.rules`):
/// the packages install it in [`RESTART_RULE_PACKAGED`]; installed otherwise, the
/// service puts a copy in [`RESTART_RULE`] and removes it with itself.
const RESTART_RULE_TEXT: &str = include_str!("../../app/linux/nuvira-restart.rules");
const RESTART_RULE_PACKAGED: &str =
    "/usr/share/polkit-1/rules.d/50-io.github.nuvira-hub.nuvira-restart.rules";
const RESTART_RULE: &str = "/etc/polkit-1/rules.d/50-io.github.nuvira-hub.nuvira-restart.rules";

/// Copies the restart rule into `/etc` when the packages did not install it
/// (polkit reads new rules by itself). Not fatal: the restart then works only
/// without apps holding unsaved work on GNOME.
fn install_restart_rule() {
    if Path::new(RESTART_RULE_PACKAGED).exists() {
        let _ = std::fs::remove_file(RESTART_RULE);
        return;
    }
    let dir = Path::new(RESTART_RULE).parent().unwrap_or(Path::new("/"));
    if !dir.is_dir() {
        return; // no polkit (or a polkit without JavaScript rules)
    }
    match std::fs::write(RESTART_RULE, RESTART_RULE_TEXT)
        .and_then(|()| std::fs::set_permissions(RESTART_RULE, std::fs::Permissions::from_mode(0o644)))
    {
        Ok(()) => info!(rule = RESTART_RULE, "polkit rule of the remote restart installed"),
        Err(e) => warn!("cannot write {RESTART_RULE}: {e}"),
    }
}

fn unit_path() -> PathBuf {
    Path::new("/etc/systemd/system").join(UNIT)
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone, Default)]
pub(crate) struct Settings {
    pub server: String,
    pub server_key: Option<String>,
    /// Who installed unattended access: their user service is stopped while the
    /// sign-in screen is shown (their systemd can outlive the session, kept by an
    /// SSH login for example, and the two agents would take the ID from each other).
    #[serde(default)]
    pub user: Option<String>,
    /// Installed for the whole computer by an administrator (`nuvira service deploy`).
    #[serde(default)]
    pub managed: bool,
    /// Profile of a customised installer of the Pro server (managed installations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The keys the organisation's policies set at their last application
    /// ([`crate::policy::Policy::set_keys`]), to say in the log when one is taken away.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_keys: Vec<String>,
}

fn settings_path() -> PathBuf {
    Path::new(SYSTEM_DIR).join("signin.json")
}

pub(crate) fn load_settings() -> Result<Settings> {
    Ok(serde_json::from_str(&std::fs::read_to_string(settings_path()).context("signin.json")?)?)
}

pub(crate) fn save_settings(settings: &Settings) -> Result<()> {
    crate::unix_shared::write_private(&settings_path(), &serde_json::to_string(settings)?)
}

pub fn installed() -> bool {
    unit_path().exists()
}

pub(crate) fn ensure_root() -> Result<()> {
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        bail!("this is done by root (sudo)");
    }
    Ok(())
}

/// A program only root can change: the packages' one, or a copy made now.
pub(crate) fn program_for_root(exe: &Path) -> Result<PathBuf> {
    let owned_by_root = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        let mut all = true;
        let mut current = Some(path);
        while let Some(p) = current {
            match std::fs::metadata(p) {
                Ok(m) if m.uid() == 0 && m.mode() & 0o022 == 0 => {}
                _ => all = false,
            }
            current = p.parent();
        }
        all
    };
    if owned_by_root(exe) {
        return Ok(exe.to_path_buf());
    }
    let copy = Path::new(PROGRAM_COPY);
    std::fs::create_dir_all(copy.parent().context("program folder")?)?;
    let partial = copy.with_extension("new");
    std::fs::copy(exe, &partial).with_context(|| exe.display().to_string())?;
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&partial, copy)?;
    label_as_program(copy);
    Ok(copy.to_path_buf())
}

/// SELinux (Fedora): a file under /usr/local/lib is a library (`lib_t`), and
/// systemd would run it as `init_t`, which may not talk to the greeter's D-Bus
/// (the screen at GDM). As a program (`bin_t`) it runs as
/// `unconfined_service_t`, as the packages' /usr/bin/nuvira does.
fn label_as_program(path: &Path) {
    if !Path::new("/sys/fs/selinux/enforce").exists() {
        return;
    }
    // Also kept by a relabelling of the whole system, when semanage is there.
    let rule = Command::new("semanage")
        .args(["fcontext", "-a", "-t", "bin_t"])
        .arg(path)
        .output()
        .is_ok_and(|o| o.status.success() || String::from_utf8_lossy(&o.stderr).contains("already defined"));
    let labelled = if rule {
        Command::new("restorecon").arg(path).status().is_ok_and(|s| s.success())
    } else {
        Command::new("chcon").args(["-t", "bin_t"]).arg(path).status().is_ok_and(|s| s.success())
    };
    if !labelled {
        warn!(path = %path.display(), "SELinux label bin_t not set: the screen at GDM may be refused");
    }
}

pub(crate) fn systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl").args(args).status().context("systemctl")?;
    if !status.success() {
        bail!("systemctl {} failed ({status})", args.join(" "));
    }
    Ok(())
}

/// As root: copies the person's ID and password from `user_data` (their data
/// folder), installs the service and starts it.
pub fn install(exe: &Path, user_data: &Path, server: &str, server_key: Option<&str>) -> Result<()> {
    ensure_root()?;
    let dir = Path::new(SYSTEM_DIR);
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    crate::system::take_key(user_data, &dir.join("device.key"))?;
    for name in COPIED.into_iter().filter(|n| *n != "device.key") {
        let from = user_data.join(name);
        let to = dir.join(name);
        match std::fs::copy(&from, &to) {
            Ok(_) => {
                std::os::unix::fs::chown(&to, Some(0), Some(0))?;
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))?;
            }
            Err(e) if name == "servers.txt" && e.kind() == std::io::ErrorKind::NotFound => {}
            // No rules of the person's: none left from an earlier copy either.
            Err(e) if name == "access.json" && e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_file(&to);
            }
            Err(e) => return Err(e).with_context(|| from.display().to_string()),
        }
    }
    let user = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(user_data).ok().and_then(|m| user_name(m.uid()))
    };
    let settings =
        Settings { server: server.to_string(), server_key: server_key.map(str::to_string), user, ..Default::default() };
    install_service(&program_for_root(exe)?, &settings)
}

/// As root: saves the settings, installs the service with `program` (one only root
/// can change) and starts it again.
pub(crate) fn install_service(program: &Path, settings: &Settings) -> Result<()> {
    ensure_root()?;
    save_settings(settings)?;
    let unit = format!(
        "[Unit]\n\
         Description=NuviraHub at the sign-in screen (unattended access)\n\
         After=display-manager.service systemd-logind.service\n\
         \n\
         [Service]\n\
         ExecStart=\"{}\" service signin-run\n\
         Restart=always\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=graphical.target\n",
        program.display()
    );
    std::fs::write(unit_path(), unit)?;
    install_restart_rule();
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT])?;
    systemctl(&["restart", UNIT])?;
    info!(unit = %unit_path().display(), program = %program.display(), "sign-in screen agent installed");
    Ok(())
}

/// As root: removes the service, root's copy of the data and of the program.
pub fn uninstall() -> Result<()> {
    remove(false)
}

/// As root: removes the service and root's copy of the program; with
/// `keep_identity` the data folder stays, with the computer's ID, password and
/// server (a managed installation removed and installed again keeps them, as
/// Windows keeps `%ProgramData%\nuvira`).
pub(crate) fn remove(keep_identity: bool) -> Result<()> {
    ensure_root()?;
    if unit_path().exists() {
        let _ = systemctl(&["disable", "--now", UNIT]);
        std::fs::remove_file(unit_path()).context("removing the service")?;
        let _ = systemctl(&["daemon-reload"]);
    }
    remove_greeter_data();
    // Served by the service just stopped (privacy mode's input blocking).
    nuvira_input::local_input::remove_socket();
    let system_dir = (!keep_identity).then_some(Path::new(SYSTEM_DIR));
    let program_dir = Path::new(PROGRAM_COPY).parent().unwrap_or(Path::new(PROGRAM_COPY));
    for path in system_dir.into_iter().chain([program_dir]) {
        match std::fs::remove_dir_all(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| path.display().to_string());
            }
            _ => {}
        }
    }
    // The rules `label_as_program` added: root's copy and the KWin greeter's program
    // (before 2026-12-02 only the first was removed, so the second stayed in the
    // local SELinux policy of Fedora KDE after an uninstall).
    if Path::new("/sys/fs/selinux/enforce").exists() {
        for program in [PROGRAM_COPY, KWIN_PROGRAM] {
            let _ = Command::new("semanage").args(["fcontext", "-d", program]).output();
        }
    }
    let _ = std::fs::remove_file(KWIN_DESKTOP);
    let _ = std::fs::remove_file(RESTART_RULE);
    info!("sign-in screen agent removed");
    Ok(())
}

/// The greeters' copies made by [`greeter_data`] (the computer's ID key, password
/// hash and server): with the service stopped nothing uses them, and left there
/// they stayed in `/run` after an uninstall until the next restart (seen on
/// Fedora 45 KDE, 2026-12-02). Only real folders named `nuvira-greeter-<uid>`.
fn remove_greeter_data() {
    let Ok(entries) = std::fs::read_dir("/run") else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|n| n.strip_prefix("nuvira-greeter-"))
            .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()));
        // `file_type` does not follow links: a link is never taken for the folder.
        if ours
            && entry.file_type().is_ok_and(|t| t.is_dir())
            && let Err(e) = std::fs::remove_dir_all(entry.path())
        {
            warn!("cannot remove {}: {e}", entry.path().display());
        }
    }
}

/// What logind says of a session (`loginctl show-session`).
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct SessionInfo {
    pub id: String,
    pub class: String,
    pub kind: String,
    pub display: String,
    pub uid: u32,
}

fn key_values(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|l| l.split_once('='))
}

fn loginctl(args: &[&str]) -> Option<String> {
    let out = Command::new("loginctl").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The active session of `seat0`, if any.
fn active_session() -> Option<SessionInfo> {
    let seat = loginctl(&["show-seat", "seat0", "-p", "ActiveSession"])?;
    let id = key_values(&seat).find(|(k, _)| *k == "ActiveSession")?.1.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let text = loginctl(&["show-session", &id, "-p", "Class", "-p", "Type", "-p", "Display", "-p", "User"])?;
    Some(parse_session(id, &text))
}

fn parse_session(id: String, text: &str) -> SessionInfo {
    let mut info = SessionInfo { id, ..Default::default() };
    for (k, v) in key_values(text) {
        match k {
            "Class" => info.class = v.trim().into(),
            "Type" => info.kind = v.trim().into(),
            "Display" => info.display = v.trim().into(),
            "User" => info.uid = v.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    info
}

/// The `-auth` file of the X server of `display` (":0"), from its command line. Only
/// of a server started by root or by the greeter's user: a process of anybody else can
/// call itself Xorg.
fn x_authority(display: &str, greeter: u32) -> Option<PathBuf> {
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else { continue };
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        if let Some(found) = x_auth_of(&args, display)
            && std::fs::read_to_string(entry.path().join("status"))
                .is_ok_and(|status| real_uid(&status).is_some_and(|uid| uid == 0 || uid == greeter))
        {
            return Some(found);
        }
    }
    None
}

/// The real uid in `/proc/<pid>/status`: who started the process, also a setuid one
/// (Xorg's wrapper), whose effective uid and files in /proc are root's.
fn real_uid(status: &str) -> Option<u32> {
    status.lines().find_map(|l| l.strip_prefix("Uid:"))?.split_whitespace().next()?.parse().ok()
}

fn x_auth_of(args: &[&[u8]], display: &str) -> Option<PathBuf> {
    let name = Path::new(std::str::from_utf8(args.first()?).ok()?).file_name()?.to_str()?;
    if !matches!(name, "Xorg" | "X" | "Xorg.bin") {
        return None;
    }
    if !args.contains(&display.as_bytes()) {
        return None;
    }
    let i = args.iter().position(|a| *a == b"-auth")?;
    Some(PathBuf::from(std::str::from_utf8(args.get(i + 1)?).ok()?))
}

pub(crate) fn password_hash() -> Result<String> {
    let text = std::fs::read_to_string(Path::new(SYSTEM_DIR).join("service.env")).context("service.env")?;
    text.lines()
        .find_map(|l| l.strip_prefix("NUVIRA_PASSWORD_HASH="))
        .map(|h| h.trim().to_string())
        .context("no password in service.env")
}

/// A data folder the greeter's user can read (the Wayland agent runs as that
/// user): a copy in `/run`, which is not kept across restarts. Its crash files
/// (`crashes`, error reports) are kept when the agent starts again (after a
/// crash, for instance), so that the next agent can send them.
fn greeter_data(uid: u32, gid: u32) -> Result<PathBuf> {
    let dir = PathBuf::from(format!("/run/nuvira-greeter-{uid}"));
    let crashes = dir.join(nuvira_crashlog::FOLDER);
    let aside = PathBuf::from(format!("/run/nuvira-greeter-{uid}.crashes"));
    let _ = std::fs::remove_dir_all(&aside);
    let kept = crashes.is_dir() && std::fs::rename(&crashes, &aside).is_ok();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    if kept && let Err(e) = std::fs::rename(&aside, &crashes) {
        warn!("crash files of the sign-in screen's agent not kept: {e}");
    }
    for name in COPIED {
        let from = Path::new(SYSTEM_DIR).join(name);
        if from.exists() {
            let to = dir.join(name);
            if name == "device.key" {
                nuvira_transport::identity::hand_over(&from, &to)?;
            } else {
                std::fs::copy(&from, &to)?;
            }
            std::os::unix::fs::chown(&to, Some(uid), Some(gid))?;
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    std::os::unix::fs::chown(&dir, Some(uid), Some(gid))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

pub(crate) fn user_name(uid: u32) -> Option<String> {
    // SAFETY: as in `primary_gid`.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() || (*pw).pw_name.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned())
    }
}

/// Stops the user service of `user`, if their systemd is running: their uid when
/// it was stopped.
pub(crate) fn stop_user_service(user: &str) -> Option<u32> {
    let uid = uid_of(user)?;
    match as_user(uid, "systemctl", &["--user", "stop", "nuvira-agent.service"]) {
        Ok(()) => info!(user, "the user's agent stopped while the sign-in screen is shown"),
        // Asked, and perhaps done later: started again afterwards as if it had stopped.
        Err(e) if e.is::<TimedOut>() => {
            warn!(user, "stopping the user's agent: {e}");
            STOP_WANTED.store(true, Ordering::SeqCst);
            let _ = std::thread::Builder::new().name("stop-user".into()).spawn(move || keep_stopping(uid));
        }
        Err(_) => return None,
    }
    Some(uid)
}

/// The agent of a person whose systemd did not answer is still to be stopped.
static STOP_WANTED: AtomicBool = AtomicBool::new(false);

/// Ends the agent of a person whose systemd does not answer, and asks again until it
/// has stopped the service: two agents with the same ID would take the connection with
/// the server from each other, and the sign-in screen could not be reached.
fn keep_stopping(uid: u32) {
    let unit = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice/nuvira-agent.service");
    while STOP_WANTED.load(Ordering::SeqCst) {
        // Only its processes; started again by the systemd once that goes on.
        if std::fs::write(Path::new(&unit).join("cgroup.kill"), "1").is_ok() {
            info!(uid, "the agent of a person whose systemd does not answer ended");
        }
        match as_user(uid, "systemctl", &["--user", "stop", "nuvira-agent.service"]) {
            Err(e) if e.is::<TimedOut>() => std::thread::sleep(Duration::from_secs(5)),
            _ => return,
        }
    }
}

/// The person's own agent, stopped for the sign-in screen, started again when
/// their session is the active one again without a new sign-in (switch user and
/// back: the autostart entry that starts it at sign-in does not run then).
fn start_user_service_again(uid: u32) {
    STOP_WANTED.store(false, Ordering::SeqCst);
    match as_user(uid, "systemctl", &["--user", "start", "nuvira-agent.service"]) {
        Ok(()) => info!(uid, "back to the person's session: their agent started again"),
        Err(e) => warn!(uid, "the person's agent not started again: {e:#}"),
    }
}

fn uid_of(user: &str) -> Option<u32> {
    let name = std::ffi::CString::new(user).ok()?;
    // SAFETY: as in `primary_gid`.
    unsafe {
        let pw = libc::getpwnam(name.as_ptr());
        if pw.is_null() { None } else { Some((*pw).pw_uid) }
    }
}

/// Runs `program` as `uid`, talking to that person's systemd and session bus (in
/// their runtime folder): `systemctl --user --machine=<user>@.host` needs
/// systemd-machined's bridge, which Fedora 44 refused ("Transport endpoint is
/// not connected"). Fails when their systemd is not running, and with [`TimedOut`]
/// when it does not answer: root's loop goes on for the others.
pub(crate) fn as_user(uid: u32, program: &str, args: &[&str]) -> Result<()> {
    let runtime = format!("/run/user/{uid}");
    if !Path::new(&runtime).join("systemd/private").exists() {
        bail!("the person's systemd is not running");
    }
    let home = home_of(uid).unwrap_or_else(|| "/".into());
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={runtime}/bus"))
        .uid(uid)
        .gid(primary_gid(uid));
    let (status, error) = run_within(&mut command, AS_USER_LIMIT).with_context(|| program.to_string())?;
    match status {
        Some(status) if status.success() => Ok(()),
        Some(_) => bail!("{program} {}: {}", args.join(" "), error.trim()),
        None => Err(TimedOut(format!("{program} {}", args.join(" "))).into()),
    }
}

/// What a command run as a person may take (starting or stopping their agent takes a
/// few seconds at most).
const AS_USER_LIMIT: Duration = Duration::from_secs(20);

/// The person's systemd did not answer within [`AS_USER_LIMIT`] (stuck or stopped).
#[derive(Debug)]
struct TimedOut(String);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: no answer within {} s", self.0, AS_USER_LIMIT.as_secs())
    }
}

impl std::error::Error for TimedOut {}

/// Runs `command` for at most `limit`, then kills it (no status): with its status, what
/// it wrote to the standard error (the first 4 KB).
fn run_within(command: &mut Command, limit: Duration) -> std::io::Result<(Option<ExitStatus>, String)> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::process::Stdio;

    let mut child =
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let mut error = vec![0u8; 4096];
    let mut len = 0;
    if let Some(mut stderr) = child.stderr.take() {
        // What is there now, without waiting: another process of the person may hold
        // the other end of the pipe open.
        // SAFETY: a valid descriptor, ours.
        unsafe { libc::fcntl(stderr.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        len = stderr.read(&mut error).unwrap_or(0);
    }
    Ok((status, String::from_utf8_lossy(&error[..len]).into_owned()))
}

fn home_of(uid: u32) -> Option<String> {
    // SAFETY: as in `primary_gid`.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        Some(std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned())
    }
}

pub(crate) fn primary_gid(uid: u32) -> u32 {
    // SAFETY: getpwuid returns a pointer into static storage or NULL; read at once.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() { uid } else { (*pw).pw_gid }
    }
}

/// The greeter's compositor is KWin (SDDM on Wayland): the pid of a `kwin_wayland`
/// of its user.
fn kwin_greeter(uid: u32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::read_dir("/proc").into_iter().flatten().flatten().find_map(|entry| {
        let dir = entry.path();
        let pid: u32 = dir.file_name()?.to_str()?.parse().ok()?;
        (std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.trim() == "kwin_wayland")
            && std::fs::metadata(&dir).is_ok_and(|m| m.uid() == uid))
        .then_some(pid)
    })
}

/// The session bus of the greeter of `uid`. GDM of Debian 13 starts the sign-in
/// screen inside `dbus-run-session`, with a bus of its own: GNOME's screen
/// capture answers only there, not on the user's `/run/user/UID/bus`. The agent
/// runs as the same user, so the address gives it nothing more.
fn greeter_bus(uid: u32) -> String {
    use std::os::unix::fs::MetadataExt;
    let of_shell = std::fs::read_dir("/proc").into_iter().flatten().flatten().find_map(|entry| {
        let dir = entry.path();
        let shell = std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.trim() == "gnome-shell")
            && std::fs::metadata(&dir).is_ok_and(|m| m.uid() == uid);
        shell.then(|| bus_in_environment(&std::fs::read(dir.join("environ")).ok()?)).flatten()
    });
    of_shell.unwrap_or_else(|| format!("unix:path=/run/user/{uid}/bus"))
}

/// The session bus named in a process environment (`/proc/PID/environ`).
fn bus_in_environment(environ: &[u8]) -> Option<String> {
    environ
        .split(|b| *b == 0)
        .find_map(|entry| entry.strip_prefix(b"DBUS_SESSION_BUS_ADDRESS="))
        .filter(|address| !address.is_empty())
        .and_then(|address| String::from_utf8(address.to_vec()).ok())
}

/// The greeter's compositor is up: on Wayland its socket exists, and a
/// `kwin_wayland_wrapper` (which makes the socket before starting KWin) has
/// started `kwin_wayland`. SDDM starts its compositor together with the greeter
/// session; the agent started before it went through the plain program, which
/// KWin does not authorise (seen on Kubuntu 26.04 after restarting SDDM).
fn greeter_compositor_ready(session: &SessionInfo) -> bool {
    use std::os::unix::fs::MetadataExt;
    if session.kind != "wayland" {
        return true;
    }
    if !Path::new(&format!("/run/user/{}/wayland-0", session.uid)).exists() {
        return false;
    }
    // `comm` is cut at 15 characters.
    let wrapper = std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|entry| {
        let dir = entry.path();
        std::fs::read_to_string(dir.join("comm")).is_ok_and(|c| c.trim() == "kwin_wayland_wr")
            && std::fs::metadata(&dir).is_ok_and(|m| m.uid() == session.uid)
    });
    !wrapper || kwin_greeter(session.uid).is_some()
}

/// KWin's authorisation for the greeter's agent: the program under its own path
/// (a hard link to root's program, a copy across file systems, renewed when the
/// program changes) and the `.desktop` file that names it.
fn prepare_kwin_program(exe: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let program = Path::new(KWIN_PROGRAM);
    let source = std::fs::metadata(exe).with_context(|| exe.display().to_string())?;
    let current = std::fs::metadata(program).ok();
    let same = current.as_ref().is_some_and(|m| m.dev() == source.dev() && m.ino() == source.ino())
        || current.as_ref().is_some_and(|m| m.len() == source.len() && m.mtime() == source.mtime());
    if !same {
        std::fs::create_dir_all(program.parent().context("program folder")?)?;
        let partial = program.with_extension("new");
        let _ = std::fs::remove_file(&partial);
        if std::fs::hard_link(exe, &partial).is_err() {
            std::fs::copy(exe, &partial).with_context(|| exe.display().to_string())?;
            std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&partial, program)?;
        label_as_program(program);
    }
    // `NoDisplay` keeps it out of the menus; KWin still takes it. Not `OnlyShowIn`
    // or `NotShowIn=KDE`: KWin then ignores the entry (tried on Plasma 6.6).
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=NuviraHub at the sign-in screen\nExec={KWIN_PROGRAM}\n\
         NoDisplay=true\nX-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1,org_kde_kwin_fake_input\n"
    );
    if std::fs::read_to_string(KWIN_DESKTOP).ok().as_deref() != Some(desktop.as_str()) {
        std::fs::create_dir_all(Path::new(KWIN_DESKTOP).parent().context("applications folder")?)?;
        std::fs::write(KWIN_DESKTOP, desktop).context(KWIN_DESKTOP)?;
    }
    Ok(program.to_path_buf())
}

/// KWin finds the `.desktop` file in the KDE service cache of its user, which at
/// the greeter has no applications: `kbuildsycoca6` looks for the menu of the
/// applications, which on Plasma systems needs `XDG_MENU_PREFIX=plasma-` (set by a
/// Plasma session, not by SDDM). The cache's file name depends on the language,
/// so it is built with KWin's own environment (`LANG`, the XDG folders). Built
/// again at every start of the greeter's agent: a few seconds, and an update of
/// packages may have rebuilt it without our entry. KWin reads the new cache a few
/// seconds later: the agent's KWin session tries again meanwhile (`nuvira_portal`).
fn rebuild_kde_cache(uid: u32, gid: u32, kwin: u32) {
    const TAKEN: [&str; 12] = [
        "LANG",
        "LANGUAGE",
        "LC_ALL",
        "LC_MESSAGES",
        "HOME",
        "XDG_RUNTIME_DIR",
        "XDG_DATA_DIRS",
        "XDG_CONFIG_DIRS",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
    ];
    let environ = std::fs::read(format!("/proc/{kwin}/environ")).unwrap_or_default();
    let mut command = Command::new("kbuildsycoca6");
    command
        .arg("--noincremental")
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", home_of(uid).unwrap_or_else(|| "/run".into()))
        .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .uid(uid)
        .gid(gid);
    for pair in environ.split(|b| *b == 0) {
        let pair = String::from_utf8_lossy(pair);
        if let Some((key, value)) = pair.split_once('=')
            && TAKEN.contains(&key)
        {
            command.env(key, value);
        }
    }
    if Path::new("/etc/xdg/menus/plasma-applications.menu").exists() {
        command.env("XDG_MENU_PREFIX", "plasma-");
    }
    match command.status() {
        Ok(status) if status.success() => info!("KDE service cache of the sign-in screen rebuilt"),
        Ok(status) => warn!(%status, "kbuildsycoca6 failed: KWin may not authorise the sign-in screen's agent"),
        Err(e) => warn!("kbuildsycoca6: {e}: KWin may not authorise the sign-in screen's agent"),
    }
}

/// The KDE service cache that KWin of the sign-in screen reads (the newest
/// `ksycoca6_*` of its cache folder: the language's, just built), with the time
/// it was written; none while one is being built (its `.lock` is there). The
/// lock and the temporary files of a build have a `.` in their name, the caches
/// none.
fn kde_cache_file(uid: u32, kwin: u32) -> Option<(PathBuf, std::time::SystemTime)> {
    let environ = std::fs::read(format!("/proc/{kwin}/environ")).unwrap_or_default();
    let var = |name: &str| {
        environ.split(|b| *b == 0).find_map(|pair| {
            let pair = String::from_utf8_lossy(pair);
            pair.split_once('=').filter(|(key, _)| *key == name).map(|(_, value)| value.to_string())
        })
    };
    let dir = var("XDG_CACHE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| var("HOME").or_else(|| home_of(uid)).map(|home| Path::new(&home).join(".cache")))?;
    let entries: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("ksycoca6_"))
        .collect();
    if entries.iter().any(|entry| entry.file_name().to_string_lossy().ends_with(".lock")) {
        return None;
    }
    entries
        .iter()
        .filter(|entry| !entry.file_name().to_string_lossy().contains('.'))
        .filter_map(|entry| Some((entry.path(), entry.metadata().ok()?.modified().ok()?)))
        .max_by_key(|(_, modified)| *modified)
}

/// The cache names our `.desktop` file. Strings are kept there as UTF-16, of
/// either byte order: both are looked for.
fn kde_cache_has_entry(cache: &Path) -> bool {
    let Ok(bytes) = std::fs::read(cache) else { return false };
    let utf16 = |big: bool| -> Vec<u8> {
        KWIN_DESKTOP
            .encode_utf16()
            .flat_map(|u| if big { u.to_be_bytes() } else { u.to_le_bytes() })
            .collect()
    };
    [utf16(true), utf16(false)].iter().any(|needle| bytes.windows(needle.len()).any(|w| w == needle.as_slice()))
}

/// KWin of the sign-in screen builds the cache again by itself when it finds it
/// out of date (after packages changed .desktop files, for example), with its own
/// environment, without `XDG_MENU_PREFIX`: "applications.menu not found", and a
/// cache without any application, ours included. When that run ends after ours,
/// KWin no longer authorises the agent ("KWin's screen cast and fake input
/// protocols not offered") until the next sign-in screen (seen 2026-12-01 on
/// Kubuntu 26.04 after installing a new build: the cache written by the
/// greeter's own rebuild, with no application). So while the agent runs, every
/// new cache is looked at, and one without our entry is built again.
struct KdeCacheWatch {
    uid: u32,
    gid: u32,
    /// The last cache found with our entry, and when it was written (none yet:
    /// the first look checks the one there).
    seen: Option<(PathBuf, std::time::SystemTime)>,
    /// Not built again before then, nor more than [`KDE_CACHE_REBUILDS`] times
    /// for one agent (a cache that never gets our entry is not built forever).
    next_rebuild: Instant,
    rebuilds: u32,
}

const KDE_CACHE_REBUILDS: u32 = 5;

impl KdeCacheWatch {
    fn new(uid: u32, gid: u32) -> Self {
        Self { uid, gid, seen: None, next_rebuild: Instant::now(), rebuilds: 0 }
    }

    fn check(&mut self) {
        let Some(kwin) = kwin_greeter(self.uid) else { return };
        let Some(current) = kde_cache_file(self.uid, kwin) else { return };
        if self.seen.as_ref() == Some(&current) {
            return;
        }
        if kde_cache_has_entry(&current.0) {
            self.seen = Some(current);
        } else if Instant::now() >= self.next_rebuild && self.rebuilds < KDE_CACHE_REBUILDS {
            // Looked at again afterwards: another build may still end after ours.
            warn!(cache = %current.0.display(), "KDE service cache of the sign-in screen without our entry (built again by KWin?): built again");
            rebuild_kde_cache(self.uid, self.gid, kwin);
            self.next_rebuild = Instant::now() + Duration::from_secs(10);
            self.rebuilds += 1;
        }
    }
}

fn start_agent(exe: &Path, settings: &Settings, hash: &str, session: &SessionInfo) -> Result<Child> {
    // SDDM on Wayland: the agent runs as the authorised program (see KWIN_PROGRAM).
    let kwin_program = match (session.kind == "wayland").then(|| kwin_greeter(session.uid)).flatten() {
        Some(kwin) => match prepare_kwin_program(exe) {
            Ok(program) => {
                rebuild_kde_cache(session.uid, primary_gid(session.uid), kwin);
                Some(program)
            }
            Err(e) => {
                warn!("KWin's sign-in screen not prepared: {e:#}");
                None
            }
        },
        None => None,
    };
    let mut command = Command::new(kwin_program.as_deref().unwrap_or(exe));
    command.args(["agent", "--signin-screen", "--server", &settings.server]);
    if let Some(key) = &settings.server_key {
        command.args(["--server-key", key]);
    }
    command.env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin").env("NUVIRA_PASSWORD_HASH", hash);
    // For the updates of root's copy (`session_at_greeter`).
    command.arg("--busy-file").arg(agent_data(session).join(BUSY));
    if session.kind == "wayland" {
        let (uid, gid) = (session.uid, primary_gid(session.uid));
        let runtime = format!("/run/user/{uid}");
        command
            .env("NUVIRA_DATA_DIR", greeter_data(uid, gid)?)
            .env("HOME", "/run")
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("WAYLAND_DISPLAY", "wayland-0")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("DBUS_SESSION_BUS_ADDRESS", greeter_bus(uid))
            .uid(uid)
            .gid(gid);
    } else {
        let display = if session.display.is_empty() { ":0".to_string() } else { session.display.clone() };
        let authority = x_authority(&display, session.uid).context("X server of the sign-in screen not found")?;
        command
            .env("NUVIRA_DATA_DIR", SYSTEM_DIR)
            .env("HOME", "/root")
            .env("DISPLAY", &display)
            .env("XAUTHORITY", authority);
    }
    command.spawn().context("starting the agent")
}

/// The greeter's agent keeps this file in its data folder during a session.
const BUSY: &str = "busy";

/// The data folder of the agent at the greeter `session`.
fn agent_data(session: &SessionInfo) -> PathBuf {
    match session.kind.as_str() {
        "wayland" => PathBuf::from(format!("/run/nuvira-greeter-{}", session.uid)),
        _ => SYSTEM_DIR.into(),
    }
}

/// A session is in progress at the sign-in screen.
fn session_at_greeter() -> bool {
    active_session().filter(|s| s.class == "greeter").is_some_and(|session| {
        crate::package_update::session_in_progress(&agent_data(&session).join(BUSY))
    })
}

/// Root's copy of the program ([`PROGRAM_COPY`]) follows the server's updates: this
/// service downloads them itself, and installs only a newer version signed with the
/// release key, outside sessions. The packages' program is updated by their timer.
fn spawn_updates(exe: &Path, settings: &Settings) {
    if exe != Path::new(PROGRAM_COPY) {
        return;
    }
    let cache = Path::new(crate::package_update::CACHE);
    if let Err(e) = std::fs::create_dir_all(cache)
        .and_then(|()| std::fs::set_permissions(cache, std::fs::Permissions::from_mode(0o700)))
    {
        warn!("no automatic updates: {}: {e}", cache.display());
        return;
    }
    let server = nuvira_transport::signal::server_or_public(&settings.server);
    nuvira_update::unix::spawn_root_updates(
        nuvira_update::update_base(server, None),
        Box::new(|| crate::package_update::busy() || session_at_greeter()),
        cache.to_path_buf(),
        Box::new(|| {
            label_as_program(Path::new(PROGRAM_COPY));
            nuvira_input::local_input::remove_socket();
            // systemd ends the greeter's agent and starts both again (`Restart=always`).
            std::process::exit(nuvira_update::unix::RESTART_EXIT);
        }),
    );
}

fn stop(agent: &mut Option<(String, Child)>) {
    if let Some((_, mut child)) = agent.take() {
        // SAFETY: a child of ours, still to be waited for.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && child.try_wait().ok().flatten().is_none() {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// SIGTERM, systemd stopping the service: the socket of the input blocking goes
/// first (left there, the person's agent took privacy mode for available), then the
/// signal's default action ends the process, as before. Only async-signal-safe calls.
extern "C" fn on_sigterm(_: libc::c_int) {
    // SAFETY: unlink, signal and raise may be called in a signal handler.
    unsafe {
        libc::unlink(nuvira_input::local_input::SOCKET_C.as_ptr());
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        libc::raise(libc::SIGTERM);
    }
}

/// `nuvira service signin-run`, the system service: an agent at the greeter while
/// it is the active session of `seat0`, none otherwise.
pub fn run() -> Result<()> {
    ensure_root().context("signin-run is started by systemd as root")?;
    let _ = tracing_subscriber::fmt().with_ansi(false).try_init();
    // SAFETY: a handler of async-signal-safe calls only; the children (agents) get the
    // default action back when they start another program.
    unsafe { libc::signal(libc::SIGTERM, on_sigterm as *const () as libc::sighandler_t) };
    let exe = std::env::current_exe().context("program path")?;
    let mut settings = load_settings()?;
    // Managed: the organisation's policies, checked again every minute below.
    let policy = crate::policy::read();
    if settings.managed {
        crate::managed::apply_policy(&mut settings, &policy)?;
        crate::managed::spawn_profile(&settings);
    }
    spawn_updates(&exe, &settings);
    let hash = password_hash()?;
    let mut handover = settings.managed.then(crate::managed::Handover::new);
    let mut next_policy_check = Instant::now() + Duration::from_secs(60);
    // Privacy mode on Wayland: the person's agent asks root to hold their local input.
    std::thread::Builder::new().name("input-block".into()).spawn(|| {
        let allowed = |uid: u32| active_session().is_some_and(|s| s.uid == uid && s.class == "user");
        if let Err(e) = nuvira_input::local_input::serve(allowed) {
            warn!("local input blocking not available: {e:#}");
        }
    })?;
    // The greeter session the agent was started for.
    let mut agent: Option<(String, Child)> = None;
    // The KDE service cache of KWin's sign-in screen, while its agent runs.
    let mut kde_cache: Option<KdeCacheWatch> = None;
    let mut next_start = Instant::now();
    // The person whose own agent was stopped for the sign-in screen (not managed).
    let mut user_stopped: Option<u32> = None;
    loop {
        let active = active_session();
        if let Some(handover) = &mut handover {
            handover.follow(active.as_ref(), &settings, &hash);
        }
        if settings.managed && Instant::now() >= next_policy_check {
            next_policy_check = Instant::now() + Duration::from_secs(60);
            if !crate::policy::read().same_for_service(&policy) {
                // Started again by systemd within 5 s, with the new settings.
                info!("the organisation's policies changed: starting again with them");
                stop(&mut agent);
                return Ok(());
            }
        }
        let greeter = active.clone().filter(|s| s.class == "greeter");
        match (&greeter, &mut agent) {
            (None, Some(_)) => {
                info!("the sign-in screen is gone: its agent ends");
                stop(&mut agent);
            }
            (Some(session), Some((id, _))) if *id != session.id => {
                info!(session = session.id, "another sign-in screen: its agent starts again");
                stop(&mut agent);
            }
            (Some(_), Some((_, child))) => {
                if let Ok(Some(status)) = child.try_wait() {
                    warn!(%status, "the sign-in screen's agent ended: started again in 5 s");
                    agent = None;
                    next_start = Instant::now() + Duration::from_secs(5);
                }
            }
            _ => {}
        }
        if agent.is_none()
            && let Some(uid) = user_stopped
            && active.as_ref().is_some_and(|s| s.class == "user" && s.uid == uid)
        {
            user_stopped = None;
            start_user_service_again(uid);
        }
        if agent.is_none() {
            kde_cache = None;
        } else if let Some(watch) = &mut kde_cache {
            watch.check();
        }
        if let Some(session) = &greeter
            && agent.is_none()
            && Instant::now() >= next_start
            && greeter_compositor_ready(session)
        {
            if let Some(user) = &settings.user
                && let Some(uid) = stop_user_service(user)
                && !settings.managed
            {
                user_stopped = Some(uid);
            }
            match start_agent(&exe, &settings, &hash, session) {
                Ok(child) => {
                    info!(pid = child.id(), session = session.id, kind = session.kind, "sign-in screen's agent started");
                    agent = Some((session.id.clone(), child));
                    kde_cache = (session.kind == "wayland" && kwin_greeter(session.uid).is_some())
                        .then(|| KdeCacheWatch::new(session.uid, primary_gid(session.uid)));
                }
                Err(e) => {
                    warn!("{e:#}");
                    next_start = Instant::now() + Duration::from_secs(5);
                }
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bus_of_the_greeter_comes_from_its_shell() {
        let environ = b"HOME=/var/lib/gdm3\0DBUS_SESSION_BUS_ADDRESS=unix:path=/tmp/dbus-x,guid=1\0LANG=C\0";
        assert_eq!(bus_in_environment(environ).as_deref(), Some("unix:path=/tmp/dbus-x,guid=1"));
        assert_eq!(bus_in_environment(b"DBUS_SESSION_BUS_ADDRESS=\0A=b\0"), None);
        assert_eq!(bus_in_environment(b"XDBUS_SESSION_BUS_ADDRESS=a\0"), None);
    }

    #[test]
    fn session_from_loginctl() {
        let s = parse_session("c2".into(), "Class=greeter\nType=x11\nDisplay=:0\nUser=117\n");
        assert_eq!(s, SessionInfo { id: "c2".into(), class: "greeter".into(), kind: "x11".into(), display: ":0".into(), uid: 117 });
    }

    #[test]
    fn our_entry_in_the_kde_cache() {
        let dir = std::env::temp_dir().join(format!("nuvira-ksycoca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ksycoca6_it_test");
        for big in [true, false] {
            let mut bytes = b"\x00\x00\x00\x6chead".to_vec();
            bytes.extend(KWIN_DESKTOP.encode_utf16().flat_map(|u| if big { u.to_be_bytes() } else { u.to_le_bytes() }));
            bytes.extend(b"tail");
            std::fs::write(&file, &bytes).unwrap();
            assert!(kde_cache_has_entry(&file), "big endian: {big}");
        }
        // A cache without applications (built without the Plasma menu), and UTF-8 alone.
        std::fs::write(&file, format!("no applications here {KWIN_DESKTOP}")).unwrap();
        assert!(!kde_cache_has_entry(&file));
        assert!(!kde_cache_has_entry(&dir.join("missing")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn authority_from_the_x_command_line() {
        let args: Vec<&[u8]> = vec![b"/usr/lib/xorg/Xorg", b"-core", b":0", b"-seat", b"seat0", b"-auth", b"/var/run/lightdm/root/:0"];
        assert_eq!(x_auth_of(&args, ":0"), Some(PathBuf::from("/var/run/lightdm/root/:0")));
        assert_eq!(x_auth_of(&args, ":1"), None);
        let other: Vec<&[u8]> = vec![b"/usr/bin/bash", b":0", b"-auth", b"x"];
        assert_eq!(x_auth_of(&other, ":0"), None);
    }

    /// A false Xorg of a person: found by its command line, refused by who started it.
    #[test]
    fn x_server_of_another_person_refused() {
        assert_eq!(real_uid("Name:\tXorg\nUid:\t1000\t0\t0\t0\nGid:\t1000\t1000\t1000\t1000\n"), Some(1000));
        assert_eq!(real_uid("Name:\tXorg\n"), None);
        // SAFETY: getuid cannot fail.
        let me = unsafe { libc::getuid() };
        if me == 0 {
            return; // root's are taken
        }
        let mut fake = Command::new("/bin/sh")
            .arg0("Xorg")
            .args(["-c", "sleep 30; :", ":4242", "-auth", "/tmp/false"])
            .spawn()
            .unwrap();
        // Until the child has started its program its command line is this test's.
        let deadline = Instant::now() + Duration::from_secs(5);
        while x_authority(":4242", me).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let (as_greeter, as_person) = (x_authority(":4242", me), x_authority(":4242", me + 1));
        let _ = fake.kill();
        let _ = fake.wait();
        assert_eq!(as_greeter, Some(PathBuf::from("/tmp/false")));
        assert_eq!(as_person, None);
    }

    /// A command that never ends is given up, also when something else keeps its
    /// standard error open; the others give their status and what they said.
    #[test]
    fn commands_have_a_time_limit() {
        let sh = |script: &str, limit: u64| {
            run_within(Command::new("/bin/sh").args(["-c", script]), Duration::from_millis(limit)).unwrap()
        };
        let (status, error) = sh("echo no bus >&2; exit 3", 10_000);
        assert_eq!((status.and_then(|s| s.code()), error.trim()), (Some(3), "no bus"));
        let start = Instant::now();
        assert!(sh("exec sleep 30", 300).0.is_none());
        assert!(sh("sleep 30 & exit 0", 10_000).0.is_some_and(|s| s.success()));
        assert!(start.elapsed() < Duration::from_secs(10));
        let error = anyhow::Error::from(TimedOut("systemctl".into()));
        assert!(error.is::<TimedOut>());
    }
}
